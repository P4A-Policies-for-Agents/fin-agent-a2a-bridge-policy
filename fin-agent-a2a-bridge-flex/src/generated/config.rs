use serde::Deserialize;
#[derive(Deserialize, Clone, Debug)]
pub struct Config {
    #[serde(alias = "accessToken")]
    pub access_token: String,
    #[serde(alias = "cardTtlMs")]
    pub card_ttl_ms: Option<i64>,
    #[serde(alias = "discoveryUserId")]
    pub discovery_user_id: Option<String>,
    #[serde(alias = "escalatedState")]
    pub escalated_state: Option<String>,
    #[serde(alias = "intercomVersion")]
    pub intercom_version: Option<String>,
    #[serde(alias = "maxBlockMs")]
    pub max_block_ms: Option<i64>,
    #[serde(alias = "maxNewConvPerUserHour")]
    pub max_new_conv_per_user_hour: Option<i64>,
    #[serde(alias = "mode")]
    pub mode: Option<String>,
    #[serde(alias = "pollIntervalMs")]
    pub poll_interval_ms: Option<i64>,
    #[serde(alias = "pushAllowedHosts")]
    pub push_allowed_hosts: Option<Vec<String>>,
    #[serde(alias = "region")]
    pub region: Option<String>,
    #[serde(alias = "responseFormat")]
    pub response_format: Option<String>,
    #[serde(alias = "streamingMode")]
    pub streaming_mode: Option<String>,
    #[serde(alias = "taskTtlMs")]
    pub task_ttl_ms: Option<i64>,
    #[serde(alias = "userIdExpr")]
    pub user_id_expr: Option<String>,
    #[serde(alias = "webhookPath")]
    pub webhook_path: Option<String>,
    #[serde(alias = "webhookSecret")]
    pub webhook_secret: String,
}
#[pdk::hl::entrypoint_flex_light]
fn init(abi: &dyn pdk::flex_abi::api::FlexAbi) -> Result<(), anyhow::Error> {
    abi.setup()?;
    Ok(())
}
