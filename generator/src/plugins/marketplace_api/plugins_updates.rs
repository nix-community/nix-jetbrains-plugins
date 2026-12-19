//! Get all plugin version infos based on a plugin's numeric ID

use anyhow::anyhow;
use reqwest::{Client, Url};
use serde::Deserialize;

const URL_PREFIX: &str = "https://plugins.jetbrains.com/api/plugins";
const URL_SUFFIX: &str = "updates";
const QUERY_SIZE: &str = "size";
const QUERY_PAGE: &str = "page";

pub type Response = Vec<ApiPluginUpdateInfo>;

#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiPluginUpdateInfo {
    pub plugin_id: u64,
    pub id: u64,
    pub version: String,
    pub listed: bool,
    pub hidden: bool,
    pub file: String,
    pub since: String,
    pub until: String,
    // We could explicitly check each IDE for compatibility, but would be annoying to parse
    //pub compatible_versions: CompatibleVersions, // IDE Key -> Version (human read-able)
    #[serde(rename = "targetOS")]
    pub target_os: Option<String>,
    pub target_arch: Option<String>,
}

pub async fn get(client: &Client, plugin_id: u64) -> Result<Option<Response>, anyhow::Error> {
    let mut url = Url::parse(URL_PREFIX)?;
    url.path_segments_mut()
        .unwrap()
        .push(&plugin_id.to_string())
        .push(URL_SUFFIX);

    let mut page_n = 1;
    let mut out = vec![];
    loop {
        let res = client
            .get(url.clone())
            .query(&[(QUERY_SIZE, "100"), (QUERY_PAGE, &page_n.to_string())])
            .send()
            .await?;
        if !res.status().is_success() {
            if res.status() == 404 || res.status() == 403 {
                return Ok(None);
            }
            return Err(anyhow!(
                "{} failed plugin updates ({}): {}",
                plugin_id,
                res.url(),
                res.status(),
            ));
        }
        let vs = serde_json::from_str::<Response>(&res.text().await?)?;
        let vs_len = vs.len();
        out.extend(vs.into_iter().filter(|v| v.listed && !v.hidden));
        if vs_len < 100 {
            break;
        }
        page_n += 1;
    }
    // The API does not reliably return updates newest-first, sort by update ID ourselves.
    out.sort_unstable_by_key(|v| std::cmp::Reverse(v.id));
    Ok(Some(out))
}
