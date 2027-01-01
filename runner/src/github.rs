use anyhow::{Context, Result};
use serde_json::{Value, json};

pub const GRAPHQL_URL: &str = "https://api.github.com/graphql";

pub async fn graphql(url: &str, token: &str, query: &str, variables: Value) -> Result<Value> {
    reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .header("User-Agent", "ferrfleet-runner")
        .json(&json!({ "query": query, "variables": variables }))
        .send()
        .await
        .context("calling the GitHub GraphQL API")?
        .error_for_status()
        .context("non-2xx from the GitHub GraphQL API")?
        .json()
        .await
        .context("decoding the GitHub GraphQL response")
}
