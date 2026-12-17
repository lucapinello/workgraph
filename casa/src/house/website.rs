//! The website of this house, as its engine uses it: to sign somebody in, for the shopping list, and to
//! say something in a chat there.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, RequestBuilder};

const SECRET_HEADER: &str = "x-casa-auth-secret";
const SECRET_FILE: &str = ".casa/auth-confirm.secret";

/// Where it is, without a slash at the end. `casa` passes it on (`CASA_GATEWAY_URL`), because another
/// house on this computer has another one.
pub fn url() -> String {
    let told = std::env::var("CASA_GATEWAY_URL").unwrap_or_default();
    match told.trim().trim_end_matches('/') {
        "" => "http://127.0.0.1:7788".into(),
        told => told.into(),
    }
}

/// A request that shows that it comes from the house itself.
///
/// Being on the same computer proves nothing: the browser of the kitchen tablet is, too. So the website
/// writes a secret into a file of the house that no browser can read, and takes a sign-in only from
/// whoever knows it. It is read anew each time, in case the website made a new one.
pub fn signed(request: RequestBuilder) -> RequestBuilder {
    match secret() {
        Some(secret) => request.header(SECRET_HEADER, secret),
        None => request,
    }
}

/// Whether this is a chat with one helper on the website. It goes by the names of the two in it, like
/// `sam__ada`; on Telegram every chat is a number.
pub fn is_chat(id: &str) -> bool {
    id.contains("__")
}

/// Say something in such a chat, as the helper in it.
pub async fn say(chat: &str, text: &str) -> Result<()> {
    let client = Client::builder().timeout(Duration::from_secs(10)).build()?;
    let said = serde_json::json!({ "thread": chat, "text": text });
    let request = client.post(format!("{}/thread/note", url())).json(&said);
    let answer = signed(request).send().await;
    let status = answer.context("the website did not answer")?.status();
    ensure!(status.is_success(), "the website did not take it: {status}");
    Ok(())
}

fn secret() -> Option<String> {
    let told = std::env::var("CASA_AUTH_CONFIRM_SECRET").unwrap_or_default();
    let secret = if told.trim().is_empty() {
        let file = std::env::var("CASA_AUTH_CONFIRM_SECRET_FILE");
        std::fs::read_to_string(file.as_deref().unwrap_or(SECRET_FILE)).ok()?
    } else {
        told
    };
    Some(secret.trim().to_string()).filter(|secret| !secret.is_empty())
}
