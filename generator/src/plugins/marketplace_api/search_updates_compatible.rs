//! Used to query numeric plugin IDs based on plugin XML IDs; ?pluginXmlId=<xmlId> -> pluginId

use anyhow::anyhow;
use reqwest::Client;
use serde::Deserialize;

const URL: &str = "https://plugins.jetbrains.com/api/search/updates/compatible";
const QUERY_PARAM: &str = "pluginXmlId";

type Response = Vec<CompatibleEntry>;

#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompatibleEntry {
    plugin_id: u64,
    plugin_xml_id: String,
}

pub async fn fetch_plugin_id(
    client: &Client,
    plugin_xml_id: &str,
) -> Result<Option<u64>, anyhow::Error> {
    let res = client
        .get(URL)
        .query(&[(QUERY_PARAM, plugin_xml_id)])
        .send()
        .await?;
    let url = res.url().clone();
    if !res.status().is_success() {
        return Err(anyhow!(
            "{} failed plugin id fetch ({}): {}",
            plugin_xml_id,
            url,
            res.status(),
        ));
    }
    let res_parsed: Response = serde_json::from_str(&res.text().await?)?;
    if res_parsed.is_empty() {
        return Ok(None);
    }
    if res_parsed.len() != 1 {
        return Err(anyhow!(
            "{} failed plugin id fetch ({}): unexpected result length",
            plugin_xml_id,
            url,
        ));
    }
    Ok(Some(res_parsed[0].plugin_id))
}
