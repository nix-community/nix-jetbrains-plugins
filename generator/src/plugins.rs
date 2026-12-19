mod marketplace_api;

use crate::ides::IdeVersion;
use crate::plugins::marketplace_api::plugins_updates::ApiPluginUpdateInfo;
use anyhow::anyhow;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use futures::stream::iter;
use futures::{StreamExt, TryStreamExt};
use log::{debug, error, info, warn};
use reqwest::Client;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::fs::exists;
use std::iter::{empty, once};
use std::mem::take;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use std::{fmt, future};
use tokio::fs::{File, read_dir, read_to_string, write};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::Command;
use tokio::sync::{RwLock, mpsc};
use tokio::time::timeout;
use tokio_retry2::strategy::LinearBackoff;
use tokio_retry2::{Retry, RetryError};
use tokio_stream::wrappers::ReadDirStream;
use version_compare::Version;
use which::which;

const ALL_PLUGINS_JSON: &str = "all_plugins.json";
const PLUGIN_IDS_CSV: &str = "plugin_ids.csv";

static NIX_PREFETCH_URL: LazyLock<PathBuf> =
    LazyLock::new(|| which("nix-prefetch-url").expect("nix-prefetch-url not in PATH"));
static NIX_STORE: LazyLock<PathBuf> =
    LazyLock::new(|| which("nix-store").expect("nix-store not in PATH"));

/// Plugins may be system-specific. This maps nixpkgs system strings to targetOS and targetArch
#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq)]
pub(crate) enum System {
    X86_64Linux,
    Aarch64Linux,
    Aarch64MacOS,
}

impl System {
    fn all() -> &'static [Self] {
        &[Self::X86_64Linux, Self::Aarch64Linux, Self::Aarch64MacOS]
    }

    fn try_from_jb_fields(target_os: Option<&str>, target_arch: Option<&str>) -> Option<Self> {
        match (target_os, target_arch) {
            (Some("Linux"), Some("X86_64")) => Some(System::X86_64Linux),
            (Some("Linux"), Some("ARM64")) => Some(System::Aarch64Linux),
            (Some("MacOS"), Some("ARM64")) => Some(System::Aarch64MacOS),
            _ => None,
        }
    }

    fn try_from_nixpkgs_system(system: &str) -> Option<Self> {
        match system {
            "x86_64-linux" => Some(System::X86_64Linux),
            "aarch64-linux" => Some(System::Aarch64Linux),
            "aarch64-darwin" => Some(System::Aarch64MacOS),
            _ => None,
        }
    }

    const fn into_nixpkgs_system(self) -> &'static str {
        match self {
            System::X86_64Linux => "x86_64-linux",
            System::Aarch64Linux => "aarch64-linux",
            System::Aarch64MacOS => "aarch64-darwin",
        }
    }
}

impl Display for System {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.into_nixpkgs_system().fmt(f)
    }
}

impl Serialize for System {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self.into_nixpkgs_system())
    }
}

impl<'de> Deserialize<'de> for System {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct _Visitor;

        impl<'de> de::Visitor<'de> for _Visitor {
            type Value = System;

            fn expecting(&self, formatter: &mut Formatter) -> fmt::Result {
                formatter.write_str("a supported nixpkgs system string")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                System::try_from_nixpkgs_system(value)
                    .ok_or_else(|| de::Error::invalid_value(de::Unexpected::Str(value), &self))
            }
        }

        deserializer.deserialize_str(_Visitor)
    }
}

type PluginVersion = String;

#[derive(Clone, Debug, Deserialize, Serialize, PartialOrd, PartialEq, Ord, Eq, Hash)]
pub struct PluginNameVersionKey(String);

impl PluginNameVersionKey {
    const SEPARATOR: &'static str = "/--/";
    fn new(name: &str, version: &str, system: Option<System>) -> Self {
        match system {
            Some(system) => Self(format!(
                "{}{}{}{}{}",
                name,
                Self::SEPARATOR,
                version,
                Self::SEPARATOR,
                system.into_nixpkgs_system()
            )),
            None => Self(format!("{}{}{}", name, Self::SEPARATOR, version)),
        }
    }
}
// Plugins for which download requests have 404ed
type FourOFourCache = HashSet<String>;

pub struct PluginDb {
    all_plugins: BTreeMap<PluginNameVersionKey, PluginDbEntry>,
    plugin_ids: BTreeMap<String, u64>,
    ides: HashMap<IdeVersion, BTreeMap<String, ResolvedVersions<PluginVersion>>>,
}

impl PluginDb {
    fn new(
        all_plugins: BTreeMap<PluginNameVersionKey, PluginDbEntry>,
        plugin_ids: BTreeMap<String, u64>,
    ) -> PluginDb {
        Self {
            all_plugins,
            plugin_ids,
            ides: Default::default(),
        }
    }

    fn insert(
        &mut self,
        ideversion: &IdeVersion,
        name: &str,
        versions: ResolvedVersions<(PluginVersion, PluginDbEntry)>,
    ) {
        if versions.is_none() {
            return;
        }
        let version_entry = self.ides.entry(ideversion.clone()).or_default();
        for (system, (version, entry)) in versions.iter() {
            self.all_plugins.insert(
                PluginNameVersionKey::new(name, version, system),
                entry.clone(),
            );
        }
        version_entry.insert(name.to_string(), versions.map(|v| v.0));
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub struct PluginDbEntry {
    #[serde(rename = "p")]
    pub path: String,
    #[serde(rename = "h")]
    pub hash: String,
}

pub async fn index(client: &Client, url: &str) -> anyhow::Result<Vec<String>> {
    Ok(client.get(url).send().await?.json().await?)
}

/// Load the plugin database, without IDE mappings.
pub async fn db_load(out_dir: &Path) -> anyhow::Result<PluginDb> {
    let all_plugins = {
        let file = out_dir.join(ALL_PLUGINS_JSON);
        if exists(&file)? {
            serde_json::from_str::<'_, BTreeMap<_, _>>(&read_to_string(file).await?)
        } else {
            Ok(Default::default())
        }
    }?;
    let plugin_ids = {
        let file = out_dir.join(PLUGIN_IDS_CSV);
        if exists(&file)? {
            let mut out = BTreeMap::new();
            let file = File::open(file).await?;
            let reader = BufReader::new(file);
            let mut lines = reader.lines();
            while let Some(line) = lines.next_line().await? {
                if line.is_empty() {
                    continue;
                }
                let (id, name) = line
                    .split_once(',')
                    .ok_or_else(|| anyhow!("invalid plugin id line (no separator)"))?;
                out.insert(name.to_string(), id.parse::<u64>()?);
            }
            Ok::<_, anyhow::Error>(out)
        } else {
            Ok(Default::default())
        }
    }?;

    Ok(PluginDb::new(all_plugins, plugin_ids))
}

/// Load the plugin database, including the IDE mappings.
/// WARNING: Does not populate build numbers for IDEs!
pub async fn db_load_full(out_dir: &Path) -> anyhow::Result<PluginDb> {
    let mut db = db_load(out_dir).await?;
    let db_mut = Arc::new(RwLock::new(&mut db));

    ReadDirStream::new(read_dir(out_dir.join("ides")).await?)
        .and_then(|file| {
            let db_mut = db_mut.clone();
            async move {
                let Some(ideversion) =
                    IdeVersion::from_json_filename(&file.file_name().to_string_lossy())
                else {
                    warn!(
                        "Invalid JSON file in ide directory skipped: {}",
                        file.path().display()
                    );
                    return Ok(());
                };
                let ide_mapping: BTreeMap<String, ResolvedVersions<PluginVersion>> =
                    serde_json::from_str(&read_to_string(file.path()).await?)?;
                let mut lck = db_mut.write().await;
                let db_mut = &mut *lck;
                db_mut.ides.insert(ideversion, ide_mapping);
                Ok(())
            }
        })
        .try_collect::<()>()
        .await?;

    Ok(db)
}

pub async fn db_update(
    client: Arc<Client>,
    db: &mut PluginDb,
    ides: &[IdeVersion],
    pluginkeys: &[String],
) -> anyhow::Result<()> {
    let fof_cache = Arc::new(RwLock::new(FourOFourCache::new()));
    let db = Arc::new(RwLock::new(db));

    let (cleanup_jobs_tx, cleanup_jobs_rx) = mpsc::channel::<String>(1024);

    tokio::spawn(cleanup_task(cleanup_jobs_rx));

    let mut futures = Vec::new();

    for pluginkey in pluginkeys {
        let fof_cache = fof_cache.clone();
        let db = db.clone();
        let client = client.clone();
        let cleanup_jobs_tx = cleanup_jobs_tx.clone();

        futures.push(async move {
            Retry::spawn(LinearBackoff::from_secs(15).take(4), move || {
                let fof_cache = fof_cache.clone();
                let db = db.clone();
                let client = client.clone();
                let cleanup_jobs_tx = cleanup_jobs_tx.clone();
                async move {
                    let res = timeout(
                        Duration::from_secs(1200),
                        process_plugin(
                            db.clone(),
                            client.clone(),
                            ides,
                            pluginkey,
                            fof_cache.clone(),
                            cleanup_jobs_tx,
                        ),
                    )
                    .await;
                    match res {
                        Ok(Ok(v)) => Ok(v),
                        Ok(Err(e)) => {
                            warn!("failed plugin processing {pluginkey}: {e}. Might retry.");
                            Err(RetryError::transient(e))
                        }
                        Err(e) => {
                            warn!(
                                "failed plugin processing {pluginkey} due to timeout. Might retry."
                            );
                            Err(RetryError::transient(anyhow!("timeout").context(e)))
                        }
                    }
                }
            })
            .await
        });
    }

    iter(futures)
        .buffered(16)
        // TODO: try_collect does not exit early. try_all does. Is there any better way to do this?
        .try_all(|()| future::ready(true))
        .await?;

    Ok(())
}

/// Various hacks to support (or skip) some very odd cases
fn hacks_for_plugin_key(pluginkey: &str) -> Option<&str> {
    match pluginkey {
        // Has invalid version numbers
        "com.valord577.mybatis-navigator" => None,
        // for all of these: ZIP contains invalid file names
        "io.github.kings1990.FastRequest" => None,
        "com.majera.intellij.codereview.gitlab" => None,
        "com.ollamapilot" => None,
        "com.qiansitu" => None,
        "de.amekudzi.microgulp" => None,
        v => Some(v),
    }
}

async fn process_plugin(
    db: Arc<RwLock<&mut PluginDb>>,
    client: Arc<Client>,
    ides: &[IdeVersion],
    pluginkey: &str,
    fof_cache: Arc<RwLock<FourOFourCache>>,
    cleanup_jobs_tx: mpsc::Sender<String>,
) -> anyhow::Result<()> {
    debug!("Processing {pluginkey}...");

    let Some(pluginkey) = hacks_for_plugin_key(pluginkey) else {
        warn!("{pluginkey}: plugin is marked as broken, skipping...");
        return Ok(());
    };

    {
        let fof_cache = fof_cache.read().await;
        if fof_cache.get(pluginkey).is_some() {
            return Ok(());
        }
    }

    let plugin_id = {
        let cached = {
            let db = db.read().await;
            db.plugin_ids.get(pluginkey).copied()
        };
        match cached {
            Some(cached) => cached,
            None => {
                let Some(id) =
                    marketplace_api::search_updates_compatible::fetch_plugin_id(&client, pluginkey)
                        .await?
                else {
                    let mut fof_cache = fof_cache.write().await;
                    warn!("{}: not available (1): skipping", pluginkey);
                    fof_cache.insert(pluginkey.to_string());
                    return Ok(());
                };
                let mut db = db.write().await;
                db.plugin_ids.insert(pluginkey.to_string(), id);
                id
            }
        }
    };

    let Some(versions) = marketplace_api::plugins_updates::get(&client, plugin_id).await? else {
        let mut fof_cache = fof_cache.write().await;
        warn!("{}: not available (2): skipping", pluginkey);
        fof_cache.insert(pluginkey.to_string());
        return Ok(());
    };

    for ide in ides {
        match supported_versions(ide, &versions) {
            ResolvedVersions::None => debug!("{pluginkey}: IDE {ide:?} not supported."),
            versions => {
                debug!("{pluginkey}: Processing for supported IDE {ide:?}");
                let entries =
                    get_db_entries(pluginkey, &versions, &db, cleanup_jobs_tx.clone()).await?;
                if entries.is_none() {
                    debug!("{pluginkey}: No DB entry");
                    continue;
                }
                debug!("{pluginkey}: updating DB entry");
                let mut lck = db.write().await;
                let db_mut = &mut *lck;
                db_mut.insert(ide, pluginkey, entries);
            }
        }
    }
    debug!("{pluginkey}: done.");
    Ok(())
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum ResolvedVersions<T> {
    None,
    /// A plugin version applicable to all supported systems
    Universal(T),
    /// One plugin version per supported system,
    Systems(BTreeMap<System, T>),
}

impl<T> ResolvedVersions<T> {
    const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    fn iter(&self) -> Box<dyn Iterator<Item = (Option<System>, &T)> + '_> {
        match self {
            ResolvedVersions::None => Box::new(empty()),
            ResolvedVersions::Universal(v) => Box::new(once((None, v))),
            ResolvedVersions::Systems(m) => Box::new(m.iter().map(|(k, v)| (Some(*k), v))),
        }
    }

    fn map<U>(self, f: impl Fn(T) -> U) -> ResolvedVersions<U> {
        match self {
            ResolvedVersions::None => ResolvedVersions::None,
            ResolvedVersions::Universal(t) => ResolvedVersions::Universal(f(t)),
            ResolvedVersions::Systems(ts) => {
                ResolvedVersions::Systems(ts.into_iter().map(|(s, t)| (s, f(t))).collect())
            }
        }
    }
}

impl<T: PartialEq> From<BTreeMap<System, T>> for ResolvedVersions<T> {
    fn from(value: BTreeMap<System, T>) -> Self {
        if value.is_empty() {
            return Self::None;
        }
        // If the map doesn't contain all systems, it can't be universal
        if value.len() == System::all().len() {
            let mut versions_iter = value.values();
            let first = versions_iter.next().unwrap();
            if versions_iter.all(|x| x == first) {
                return Self::Universal(value.into_values().next().unwrap());
            }
        }
        Self::Systems(value)
    }
}

impl<T: Display> Display for ResolvedVersions<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ResolvedVersions::None => "<None>".fmt(f),
            ResolvedVersions::Universal(v) => v.fmt(f),
            ResolvedVersions::Systems(vs) => {
                let len = vs.len();
                for (i, (k, v)) in vs.iter().enumerate() {
                    k.fmt(f)?;
                    ": ".fmt(f)?;
                    v.fmt(f)?;
                    if i != len - 1 {
                        ", ".fmt(f)?;
                    }
                }
                Ok(())
            }
        }
    }
}

fn supported_versions(
    ide: &IdeVersion,
    versions: &[ApiPluginUpdateInfo],
) -> ResolvedVersions<ApiPluginUpdateInfo> {
    let build_version = Version::from(&ide.build_number).unwrap();
    let mut collected = BTreeMap::new();
    for system in System::all() {
        collected.insert(system, None);
    }
    for info in versions {
        if !info.since.is_empty()
            && build_version < Version::from(&info.since.replace(".*", ".0")).unwrap()
        {
            continue;
        }
        if !info.until.is_empty()
            && build_version > Version::from(&info.until.replace(".*", ".99999999")).unwrap()
        {
            continue;
        }

        // Trying to parse the versions and comparing them with version_compare is unreliable at
        // best. `plugins_updates::get` returns updates sorted newest first (by update ID), so we
        // rely on that instead.

        // If this does NOT have target_arch and target_os set, it's universal
        if info.target_os.is_none() && info.target_arch.is_none() {
            for system in System::all() {
                collected
                    .get_mut(&system)
                    .unwrap()
                    .get_or_insert(info.clone());
            }
            break; // no reason to continue, we have all systems filled now
        } else if let Some(system) =
            System::try_from_jb_fields(info.target_os.as_deref(), info.target_arch.as_deref())
        {
            collected
                .get_mut(&system)
                .unwrap()
                .get_or_insert(info.clone());
        }
    }
    ResolvedVersions::from(
        collected
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (*k, v)))
            .collect::<BTreeMap<_, _>>(),
    )
}

async fn get_db_entries(
    pluginkey: &str,
    versions: &ResolvedVersions<ApiPluginUpdateInfo>,
    current_db: &RwLock<&mut PluginDb>,
    cleanup_jobs_tx: mpsc::Sender<String>,
) -> anyhow::Result<ResolvedVersions<(PluginVersion, PluginDbEntry)>> {
    Ok(match versions {
        ResolvedVersions::None => ResolvedVersions::None,
        ResolvedVersions::Universal(v) => ResolvedVersions::Universal((
            v.version.clone(),
            get_db_entry(None, pluginkey, v, current_db, &cleanup_jobs_tx.clone()).await?,
        )),
        ResolvedVersions::Systems(vs) => {
            let mut out = BTreeMap::new();
            for (system, v) in vs {
                out.insert(
                    *system,
                    (
                        v.version.clone(),
                        get_db_entry(
                            Some(*system),
                            pluginkey,
                            v,
                            current_db,
                            &cleanup_jobs_tx.clone(),
                        )
                        .await?,
                    ),
                );
            }
            ResolvedVersions::from(out)
        }
    })
}

async fn get_db_entry(
    system: Option<System>,
    pluginkey: &str,
    info: &ApiPluginUpdateInfo,
    current_db: &RwLock<&mut PluginDb>,
    cleanup_jobs_tx: &mpsc::Sender<String>,
) -> anyhow::Result<PluginDbEntry> {
    let key = PluginNameVersionKey::new(pluginkey, &info.version, system);
    // Look in current_db
    {
        let db_lck = current_db.read().await;
        let v = db_lck.all_plugins.get(&key);
        if let Some(v) = v {
            return Ok(v.clone());
        }
    };

    info!(
        "{}@{}: Plugin not yet cached, downloading for hash...",
        pluginkey, info.version
    );

    const PREFIX_OF_ALL_URLS: &str = "https://downloads.marketplace.jetbrains.com/files";
    let url = format!("{}/{}", PREFIX_OF_ALL_URLS, info.file);

    let is_jar = url.ends_with(".jar");
    let hash_nix32 = get_nix32_hash(
        &format!("{}-{}-source", pluginkey, info.version)
            .replace(|c: char| !c.is_alphanumeric(), "-"),
        &url,
        !is_jar,
        is_jar,
        cleanup_jobs_tx,
    )
    .await?;
    let hash = BASE64_STANDARD.encode(
        nix_base32::from_nix_base32(&hash_nix32)
            .ok_or_else(|| anyhow!("{}@{}: failed decoding nix hash", pluginkey, info.version))?,
    );

    let path = url
        .strip_prefix(PREFIX_OF_ALL_URLS)
        .expect("expect all URLs to start with prefix.")
        .to_string();

    Ok(PluginDbEntry { path, hash })
}

async fn get_nix32_hash(
    name: &str,
    url: &str,
    unpack: bool,
    executable: bool,
    cleanup_jobs_tx: &mpsc::Sender<String>,
) -> anyhow::Result<String> {
    let mut parameters = Vec::with_capacity(8);
    parameters.push("--print-path");
    parameters.push("--type");
    parameters.push("sha256");
    parameters.push("--name");
    parameters.push(name);
    if unpack {
        parameters.push("--unpack");
    }
    if executable {
        parameters.push("--executable");
    }
    parameters.push(url);

    let child = Command::new(&*NIX_PREFETCH_URL)
        .args(parameters)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let result = child.wait_with_output().await?;
    if !result.status.success() {
        return Err(anyhow!("nix-prefetch-url failed for {url}"));
    }
    let out = String::from_utf8(result.stdout)?.trim().to_string();
    let Some((hash, path)) = &out.split_once('\n') else {
        return Err(anyhow!(
            "nix-prefetch-url generated invalid output to stdout: {out}"
        ));
    };

    // We forget the store path again to save disk space
    let _ = cleanup_jobs_tx.send(path.to_string()).await;

    Ok(hash.to_string())
}

async fn cleanup_task(mut cleanup_jobs_rx: mpsc::Receiver<String>) {
    while let Some(path) = cleanup_jobs_rx.recv().await {
        debug!("processing cleanup job for {path}");
        if let Ok(mut child) = Command::new(&*NIX_STORE)
            .args(["--delete", &path])
            .stdout(Stdio::piped())
            .spawn()
            .inspect_err(|e| error!("failed to spawn nix-store --delete: {e}"))
            && let Err(e) = child.wait().await
        {
            error!("error with nix-store --delete: {e}")
        }
        debug!("cleanup entries pending: {}", cleanup_jobs_rx.len());
    }
}

pub async fn db_save(output_folder: &Path, db: PluginDb) -> anyhow::Result<()> {
    // all plugins
    let out_path = output_folder.join(ALL_PLUGINS_JSON);
    debug!("Generating {out_path:?}...");
    write(out_path, serde_json::to_string_pretty(&db.all_plugins)?).await?;

    // plugin ids
    let out_path = output_folder.join(PLUGIN_IDS_CSV);
    debug!("Generating {out_path:?}...");
    let file = File::create(out_path).await?;
    let mut writer = BufWriter::new(file);
    for (name, id) in db.plugin_ids {
        writer
            .write_all(format!("{id},{name}\n").as_bytes())
            .await?;
    }
    writer.flush().await?;

    // mappings
    let output_folder = output_folder.join("ides");
    for (ide, plugins) in db.ides {
        let out_path = output_folder.join(ide.to_json_filename());
        debug!("Generating {out_path:?}...");
        write(out_path, serde_json::to_string_pretty(&plugins)?).await?;
    }
    Ok(())
}

pub async fn db_cleanup(db: &mut PluginDb) -> anyhow::Result<()> {
    let (used_version_keys, _used_name_keys): (HashSet<_>, HashSet<_>) = db
        .ides
        .values()
        .flat_map(|ides| {
            ides.iter().flat_map(|(name, versions)| {
                versions.iter().map(move |(system, version)| {
                    (PluginNameVersionKey::new(name, version, system), name)
                })
            })
        })
        .collect();

    db.all_plugins = take(&mut db.all_plugins)
        .into_iter()
        .filter(|(k, _)| used_version_keys.contains(k))
        .collect();
    // we keep all IDs for now to avoid unnecessary requests on subsequent runs
    //db.plugin_ids = take(&mut db.plugin_ids)
    //    .into_iter()
    //    .filter(|(k, _)| used_name_keys.contains(k))
    //    .collect();

    Ok(())
}
