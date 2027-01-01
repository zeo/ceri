use super::*;
use serde_json::{Value as Json, json};

const MAX_REQUEST: usize = 8 * 1024 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const INVALID: &str = "Invalid extension fetch";

pub(super) type Access<'a> = dyn Fn(&AppUrl) -> Result<bool, String> + 'a;

// only fetch and Request may resolve web addresses outside the package
pub(super) fn resolve(base: &AppUrl, input: &str) -> Result<AppUrl, crate::NavigationError> {
    if base.scheme() == "chrome-extension"
        && let Some(url) = crate::weburl::Url::parse(input, None)
        && matches!(url.scheme(), "http" | "https")
    {
        if !url.username().is_empty() || !url.password().is_empty() {
            return Err(crate::NavigationError::WrongOrigin);
        }
        return AppUrl::parse_web(&url.to_string());
    }
    base.resolve(input)
}

pub(super) fn encode(asked: &netfetch::Asked, id: u32) -> Option<String> {
    let request = &asked.request;
    if request.body().len() > MAX_BODY {
        return None;
    }
    let payload = json!({
        "id": id,
        "url": request.url().to_string(),
        "method": request.method(),
        "headers": request.headers(),
        "body": base64(request.body()),
        "mode": asked.policy.mode,
        "credentials": asked.policy.credentials,
        "cache": fetch_cache_mode_name(&asked.policy.cache),
        "redirect": fetch_redirect_mode_name(asked.policy.redirect),
        "integrity": asked.policy.integrity
    })
    .to_string();
    (payload.len() <= MAX_REQUEST).then_some(payload)
}

// the browser supplies the identity, policy and current grants for this worker or popup
pub fn fetch_for_extension(
    id: &str,
    policy: Option<&str>,
    payload: &str,
    provider: &dyn ResourceProvider,
    access: impl Fn(&AppUrl) -> Result<bool, String>,
) -> Result<String, String> {
    fetch_for_extension_with_files(id, policy, payload, provider, &BTreeMap::new(), access)
}

pub fn fetch_for_extension_with_files(
    id: &str,
    policy: Option<&str>,
    payload: &str,
    provider: &dyn ResourceProvider,
    files: &BTreeMap<String, Vec<u8>>,
    access: impl Fn(&AppUrl) -> Result<bool, String>,
) -> Result<String, String> {
    if payload.len() > MAX_REQUEST {
        return Err(INVALID.into());
    }
    let entry = AppUrl::extension_script(id, "worker.js").ok_or(INVALID)?;
    let mut args: Json = serde_json::from_str(payload).map_err(|_| INVALID)?;
    let target = args["url"].as_str().ok_or(INVALID)?;
    let url = if target.starts_with("chrome-extension://") {
        entry
            .resolve(target)
            .map_err(|_| INVALID)?
            .without_fragment()
    } else {
        AppUrl::parse_web(target).map_err(|_| INVALID)?
    };
    let method =
        cors::request_method(args["method"].as_str().ok_or(INVALID)?).map_err(|_| INVALID)?;
    let mut headers = crate::navigation::normalize_headers(
        serde_json::from_value(args["headers"].take()).map_err(|_| INVALID)?,
    )
    .map_err(|_| INVALID)?;
    if headers.len() > 1024
        || headers
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum::<usize>()
            > 128 * 1024
    {
        return Err(INVALID.into());
    }
    let body = crate::image::decode_base64(args["body"].as_str().ok_or(INVALID)?)
        .filter(|data| data.len() <= MAX_BODY)
        .ok_or(INVALID)?;
    let options = cors::RequestPolicy::default()
        .read(
            |key| {
                args.get(key)?
                    .as_str()
                    .map(|text| Value::String(text.into()))
            },
            None,
        )
        .map_err(|_| INVALID)?;
    options.settle(&method, &mut headers).map_err(|_| INVALID)?;
    let request = ResourceRequest::new(url, method, headers, body)
        .map_err(|_| INVALID)?
        .with_cache_mode(options.cache.clone());
    let origin = format!("chrome-extension://{id}");
    let mut policies = Policies::default();
    policies.set_self_origin(&origin);
    if let Some(policy) = policy {
        policies.add(policy);
    }
    if request.url().scheme() == "chrome-extension" {
        let url = request.url();
        let address = url.to_string();
        policies.url(Directive::Connect, &address, Initiator::default())?;
        let resource = crate::navigation::packaged_resource(files, url)
            .map_err(|_| INVALID)?
            .ok_or("Failed to fetch")?;
        let range = request.headers().get("range").map(String::as_str);
        let response = content::packaged_response(address, resource, range, &options.integrity)
            .ok_or("Failed to fetch")?;
        return encode_response(response);
    }
    let check = |url: &AppUrl| {
        if !url.is_web() {
            return Err(INVALID.into());
        }
        policies.url(Directive::Connect, &url.to_string(), Initiator::default())?;
        access(url)
    };
    let mut web = cors::WebFetch::new(origin, &options, Default::default());
    let resolved = resolve_runtime_response_with_redirects(
        &ResourceBundle::default(),
        Some(provider),
        &request,
        options.redirect,
        Some(&mut web),
        Manner::Granted(&check),
        &mut Route::default(),
    )
    .map_err(|_| "Failed to fetch")?
    .ok_or("Failed to fetch")?;
    let response = web.filter(
        resolved,
        matches!(options.redirect, FetchRedirectMode::Manual),
    );
    if !options.integrity.is_empty()
        && (response.status == 0 || !cors::integrity_holds(&options.integrity, &response.body))
    {
        return Err("Failed to fetch".into());
    }
    encode_response(response)
}

fn encode_response(response: cors::Filtered) -> Result<String, String> {
    if response.body.len() > MAX_RESPONSE {
        return Err("Failed to fetch".into());
    }
    Ok(json!({
        "url": response.url, "status": response.status,
        "mime": response.mime, "headers": response.headers,
        "body": base64(&response.body), "redirected": response.redirected,
        "type": response.kind
    })
    .to_string())
}

pub(super) fn decode(text: &str) -> Option<cors::Filtered> {
    let mut value: Json = serde_json::from_str(text).ok()?;
    Some(cors::Filtered {
        hidden: None,
        status_text: String::new(),
        url: value["url"].as_str()?.into(),
        status: value["status"].as_u64()?.try_into().ok()?,
        mime: value["mime"].as_str()?.into(),
        headers: serde_json::from_value(value["headers"].take()).ok()?,
        body: crate::image::decode_base64(value["body"].as_str()?)?,
        redirected: value["redirected"].as_bool()?,
        kind: value["type"].as_str()?.into(),
    })
}
