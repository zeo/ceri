use crate::navigation::{
    AppUrl, NavigationError, Resource, ResourceProvider, ResourceRequest, ResourceResponse,
};
use std::collections::BTreeMap;
use std::time::Duration;
use ureq::Agent;
use ureq::http::Request;
use ureq::tls::{RootCerts, TlsConfig};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct NativeHttpProvider {
    agent: Agent,
    base_url: String,
}

impl NativeHttpProvider {
    pub fn new(base_url: impl Into<String>) -> Result<Self, NavigationError> {
        let base_url = validate_base_url(base_url.into())?;
        let config = Agent::config_builder()
            .https_only(true)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(DEFAULT_TIMEOUT))
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .build();
        Ok(Self {
            agent: config.new_agent(),
            base_url,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn target_url(&self, url: &AppUrl) -> String {
        // a web address holds its path escaped already
        let path = match url.is_custom_origin() {
            true => url.path().to_string(),
            false => encode_path(url.path()),
        };
        let mut target = format!("{}{}", self.base_url, path);
        if !url.query().is_empty() {
            target.push('?');
            target.push_str(url.query());
        }
        target
    }

    fn request_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<ResourceResponse, NavigationError> {
        let target = self.target_url(request.url());
        let path = request.url().path().to_string();
        let mut builder = Request::builder().method(request.method()).uri(&target);
        for (name, value) in request.headers() {
            builder = builder.header(name, value);
        }
        let request = builder.body(request.body().to_vec()).map_err(|error| {
            NavigationError::ResourceProvider(format!("could not build HTTP request: {error}"))
        })?;
        let mut response = run_request(&self.agent, request)
            .map_err(|error| NavigationError::ResourceProvider(error.to_string()))?;
        let status = response.status().as_u16();
        let mut headers = BTreeMap::new();
        for (name, value) in response.headers() {
            let value = value.to_str().map_err(|error| {
                NavigationError::ResourceProvider(format!(
                    "response header {} is not visible text: {error}",
                    name.as_str()
                ))
            })?;
            headers.insert(name.as_str().to_string(), value.to_string());
        }
        let mime_type = headers
            .get("content-type")
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| mime_type_for_path(&path).to_string());
        let body = response
            .body_mut()
            .read_to_vec()
            .map_err(|error| NavigationError::ResourceProvider(error.to_string()))?;
        ResourceResponse::new(status, mime_type, headers, body)
    }
}

// a single bounded https call for hosts that mediate outside requests themselves. a redirect is
// handed back instead of followed, so an origin the host allows can't lead to one it doesn't
pub fn request_external(
    request: &crate::navigation::ExternalRequest,
) -> Result<ResourceResponse, NavigationError> {
    let agent = Agent::config_builder()
        .https_only(true)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(DEFAULT_TIMEOUT))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .new_agent();
    let mut builder = Request::builder()
        .method(request.method())
        .uri(request.url());
    for (name, value) in request.headers() {
        builder = builder.header(name, value);
    }
    let outgoing = builder.body(request.body().to_vec()).map_err(|error| {
        NavigationError::ResourceProvider(format!("could not build HTTP request: {error}"))
    })?;
    let mut response = run_request(&agent, outgoing)
        .map_err(|error| NavigationError::ResourceProvider(error.to_string()))?;
    let status = response.status().as_u16();
    let mut headers = BTreeMap::new();
    for (name, value) in response.headers() {
        if let Ok(value) = value.to_str() {
            headers.insert(name.as_str().to_string(), value.to_string());
        }
    }
    let mime_type = headers
        .get("content-type")
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let body = response
        .body_mut()
        .read_to_vec()
        .map_err(|error| NavigationError::ResourceProvider(error.to_string()))?;
    ResourceResponse::new(status, mime_type, headers, body)
}

impl ResourceProvider for NativeHttpProvider {
    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        let response = self.request_response(&ResourceRequest::get(url.clone()))?;
        if !(200..300).contains(&response.status()) {
            return Ok(None);
        }
        Ok(Some(Resource::new(
            response.mime_type(),
            response.body().to_vec(),
        )))
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.request_response(request).map(Some)
    }
}

// ureq 3 leaves retries to its caller: a safe request whose connection the server had already
// closed, as a pooled one can be, goes out once more on a fresh connection as browsers send it
pub(crate) fn run_request(
    agent: &Agent,
    request: Request<Vec<u8>>,
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    let again = matches!(request.method().as_str(), "GET" | "HEAD" | "OPTIONS").then(|| {
        let mut copy = Request::new(request.body().clone());
        *copy.method_mut() = request.method().clone();
        *copy.uri_mut() = request.uri().clone();
        *copy.headers_mut() = request.headers().clone();
        copy
    });
    match (agent.run(request), again) {
        (Err(ureq::Error::Io(error)), Some(again))
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            agent.run(again)
        }
        (outcome, _) => outcome,
    }
}

fn validate_base_url(base_url: String) -> Result<String, NavigationError> {
    let base_url = base_url.trim().trim_end_matches('/').to_string();
    let Some(authority_and_path) = base_url.strip_prefix("https://") else {
        return Err(NavigationError::InsecureScheme);
    };
    let authority = authority_and_path
        .split_once('/')
        .map_or(authority_and_path, |(authority, _)| authority);
    if authority.is_empty()
        || authority.contains('@')
        || base_url.chars().any(|character| character.is_whitespace())
        || base_url.contains(['?', '#', '\0'])
    {
        return Err(NavigationError::InvalidUrl(base_url));
    }
    Ok(base_url)
}

fn encode_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn mime_type_for_path(path: &str) -> &'static str {
    let extension = path.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension.to_ascii_lowercase().as_str() {
        "css" => "text/css",
        "htm" | "html" => "text/html",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "wasm" => "application/wasm",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_get_whose_pooled_connection_was_closed_is_sent_again() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener should bind");
        let address = listener
            .local_addr()
            .expect("listener should have an address");
        // each connection answers one request and stays open as if alive, but the first is closed
        // just after the client has taken it from the pool for its next request
        let server = std::thread::spawn(move || {
            let mut kept = Vec::new();
            for (index, stream) in listener.incoming().take(2).enumerate() {
                let mut stream = stream.expect("connection should arrive");
                let mut reader = BufReader::new(stream.try_clone().expect("stream should clone"));
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                    line.clear();
                }
                stream
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\ncontent-length: 1\r\n\r\n{index}").as_bytes(),
                    )
                    .expect("response should write");
                if index == 0 {
                    std::thread::sleep(Duration::from_millis(50));
                    drop(stream);
                } else {
                    kept.push(stream);
                }
            }
            kept
        });
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let get = || {
            Request::get(format!("http://{address}/"))
                .body(Vec::new())
                .expect("request should build")
        };
        let mut first = run_request(&agent, get()).expect("first request should succeed");
        assert_eq!(
            first.body_mut().read_to_string().expect("body should read"),
            "0"
        );
        let mut second = run_request(&agent, get()).expect("second request should be sent again");
        assert_eq!(
            second
                .body_mut()
                .read_to_string()
                .expect("body should read"),
            "1"
        );
        drop(agent);
        let _ = server.join();
    }

    #[test]
    fn validates_https_base_urls_without_creating_a_listener() {
        let provider = NativeHttpProvider::new("https://example.test/app/")
            .expect("HTTPS provider base should be accepted");
        assert_eq!(provider.base_url(), "https://example.test/app");
        let url = AppUrl::parse("https://app.ceri.invalid/docs/hello world?q=rust")
            .expect("app URL should parse");
        assert_eq!(
            provider.target_url(&url),
            "https://example.test/app/docs/hello%20world?q=rust"
        );
    }

    #[test]
    fn rejects_insecure_or_credentialed_base_urls() {
        assert!(matches!(
            NativeHttpProvider::new("http://example.test"),
            Err(NavigationError::InsecureScheme)
        ));
        assert!(matches!(
            NativeHttpProvider::new("https://user@example.test"),
            Err(NavigationError::InvalidUrl(_))
        ));
    }

    #[test]
    fn encodes_paths_and_infers_common_mime_types() {
        assert_eq!(
            encode_path("/docs/café file.html"),
            "/docs/caf%C3%A9%20file.html"
        );
        assert_eq!(mime_type_for_path("/data/config.json"), "application/json");
        assert_eq!(
            mime_type_for_path("/assets/unknown.bin"),
            "application/octet-stream"
        );
    }
}
