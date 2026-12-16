//! The website of this house, as its engine uses it: to sign somebody in, and for the shopping list.

use reqwest::RequestBuilder;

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
