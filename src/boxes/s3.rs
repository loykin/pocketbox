//! What backups need of S3 and of those that have the same interface: objects in parts, copies of
//! parts within the storage, and lists. Requests are signed as "AWS Signature Version 4" has it.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};
use ureq::{Agent, AgentBuilder, Response};
use wasmtime::{Result, bail, format_err};

/// No answer of the storage that is not data is longer.
const MAX_TEXT: u64 = 16 << 20;
const TRIES: u32 = 4;

#[derive(Clone, Default)]
struct Keys {
    id: String,
    secret: String,
    token: Option<String>,
}

/// Where keys come from that are good for some time only.
enum Source {
    Fixed,
    Container { url: String },
    Machine { url: String },
}

pub struct S3 {
    agent: Agent,
    region: String,
    bucket: String,
    /// The one of an own server, in place of that of AWS.
    endpoint: Option<String>,
    source: Source,
    keys: Mutex<(Keys, Instant)>,
}

pub struct Object {
    pub key: String,
    pub size: u64,
    pub etag: String,
}

/// An answer that is an error.
pub struct Refused {
    pub code: String,
    message: String,
    region: Option<String>,
}

impl From<Refused> for wasmtime::Error {
    fn from(e: Refused) -> Self {
        // It is what somebody else wrote.
        let text: String = format!("the storage says: {} {}", e.code, e.message);
        format_err!("{}", text.trim_end().escape_debug())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], text: &[u8]) -> [u8; 32] {
    let mut block = [0; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x36))
        .chain_update(text)
        .finalize();
    let outer = Sha256::new().chain_update(block.map(|b| b ^ 0x5c));
    outer.chain_update(inner).finalize().into()
}

/// Everything but what never has a meaning in an address.
fn encode(text: &str, slash: bool) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b'/' if slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The header that says who asks. `headers` are all others, `path` and `query` as they are sent.
fn authorization(
    keys: &Keys,
    region: &str,
    method: &str,
    path: &str,
    query: &str,
    headers: &BTreeMap<String, String>,
) -> String {
    let names: Vec<&str> = headers.keys().map(String::as_str).collect();
    let names = names.join(";");
    let lines: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let (time, body) = (&headers["x-amz-date"], &headers["x-amz-content-sha256"]);
    let request = format!("{method}\n{path}\n{query}\n{lines}\n{names}\n{body}");
    let day = &time[..8];
    let scope = format!("{day}/{region}/s3/aws4_request");
    let request = hex(&Sha256::digest(request));
    let text = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{request}");
    let mut key = hmac(format!("AWS4{}", keys.secret).as_bytes(), day.as_bytes());
    for part in [region, "s3", "aws4_request", &text] {
        key = hmac(&key, part.as_bytes());
    }
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={}",
        keys.id,
        hex(&key)
    )
}

/// What the first element of that name has in it.
pub fn element(xml: &str, name: &str) -> Option<String> {
    let start = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let end = start + xml[start..].find(&format!("</{name}>"))?;
    let mut text = xml[start..end].to_string();
    for (from, to) in [
        ("&quot;", "\""),
        ("&#34;", "\""),
        ("&apos;", "'"),
        ("&#39;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&amp;", "&"),
    ] {
        text = text.replace(from, to);
    }
    Some(text)
}

pub fn text(answer: Response) -> Result<String> {
    let mut text = String::new();
    answer
        .into_reader()
        .take(MAX_TEXT)
        .read_to_string(&mut text)?;
    Ok(text)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// What the files of the AWS tools say about the profile in use.
fn profile() -> BTreeMap<String, String> {
    let name = env("AWS_PROFILE").unwrap_or_else(|| "default".into());
    let home = PathBuf::from(
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default(),
    );
    let mut found = BTreeMap::new();
    for (variable, file) in [
        ("AWS_CONFIG_FILE", "config"),
        ("AWS_SHARED_CREDENTIALS_FILE", "credentials"),
    ] {
        let path = env(variable).map_or_else(|| home.join(".aws").join(file), PathBuf::from);
        let mut ours = false;
        for line in std::fs::read_to_string(path).unwrap_or_default().lines() {
            if let Some(section) = line.trim().strip_prefix('[') {
                let section = section.split(']').next().unwrap_or_default().trim();
                let section = section.strip_prefix("profile ").unwrap_or(section);
                ours = section.trim() == name;
            } else if ours
                && !line.trim_start().starts_with('#')
                && let Some((key, value)) = line.split_once('=')
            {
                found.insert(key.trim().to_lowercase(), value.trim().to_string());
            }
        }
    }
    found
}

/// Asks one of the services that give programs in a cloud their keys. They are close by.
fn ask(method: &str, url: &str, header: Option<(&str, &str)>) -> Result<String> {
    let agent = AgentBuilder::new()
        .timeout(Duration::from_secs(2))
        .redirects(0)
        .build();
    let mut request = agent.request(method, url);
    if let Some((name, value)) = header {
        request = request.set(name, value);
    }
    text(request.call().map_err(|e| format_err!("{e}"))?)
}

impl Source {
    fn keys(&self) -> Result<Keys> {
        let answer = match self {
            Self::Fixed => bail!("no keys"),
            Self::Container { url } => {
                let token = match env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
                    Some(path) => Some(std::fs::read_to_string(path)?.trim().to_string()),
                    None => env("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
                };
                ask("GET", url, token.as_deref().map(|t| ("Authorization", t)))?
            }
            Self::Machine { url } => {
                let ttl = ("X-aws-ec2-metadata-token-ttl-seconds", "300");
                let token = ask("PUT", &format!("{url}/latest/api/token"), Some(ttl))?;
                let token = Some(("X-aws-ec2-metadata-token", token.trim()));
                let roles = format!("{url}/latest/meta-data/iam/security-credentials/");
                let role = ask("GET", &roles, token)?;
                let role = role.lines().next().unwrap_or_default().trim();
                ask("GET", &format!("{roles}{role}"), token)?
            }
        };
        let answer: serde_json::Value = serde_json::from_str(&answer)?;
        let get = |name: &str| answer[name].as_str().map(String::from);
        match (get("AccessKeyId"), get("SecretAccessKey")) {
            (Some(id), Some(secret)) => Ok(Keys {
                id,
                secret,
                token: get("Token"),
            }),
            _ => bail!("the cloud gave no keys"),
        }
    }
}

fn find_keys(profile: &BTreeMap<String, String>) -> Result<(Source, Keys)> {
    let get = |name: &str| env(&name.to_uppercase());
    for from in [&get as &dyn Fn(&str) -> Option<String>, &|name| {
        profile.get(name).cloned()
    }] {
        if let (Some(id), Some(secret)) = (from("aws_access_key_id"), from("aws_secret_access_key"))
        {
            let token = from("aws_session_token");
            return Ok((Source::Fixed, Keys { id, secret, token }));
        }
    }
    let container = env("AWS_CONTAINER_CREDENTIALS_FULL_URI").or_else(|| {
        env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
            .map(|path| format!("http://169.254.170.2{path}"))
    });
    let source = if let Some(url) = container {
        Source::Container { url }
    } else if profile.keys().any(|k| k.starts_with("sso_"))
        || profile.contains_key("credential_process")
        || env("AWS_EC2_METADATA_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        Source::Fixed
    } else {
        let url = env("AWS_EC2_METADATA_SERVICE_ENDPOINT");
        let url = url.unwrap_or_else(|| "http://169.254.169.254".into());
        Source::Machine {
            url: url.trim_end_matches('/').into(),
        }
    };
    let keys = source.keys().map_err(|_| {
        format_err!(
            "no keys for S3: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or have them in \
             ~/.aws/credentials (after a login with the AWS command, \
             `aws configure export-credentials --format env` shows them)"
        )
    })?;
    Ok((source, keys))
}

impl S3 {
    pub fn new(bucket: &str) -> Result<Self> {
        let good = |b: u8| b.is_ascii_alphanumeric() || b"-._".contains(&b);
        if bucket.is_empty() || !bucket.bytes().all(good) {
            bail!("{bucket:?} is not the name of a bucket");
        }
        let profile = profile();
        let endpoint = env("AWS_ENDPOINT_URL_S3")
            .or_else(|| env("AWS_ENDPOINT_URL"))
            .or_else(|| profile.get("endpoint_url").cloned())
            .map(|url| url.trim_end_matches('/').to_string());
        let region = env("AWS_REGION")
            .or_else(|| env("AWS_DEFAULT_REGION"))
            .or_else(|| profile.get("region").cloned())
            .unwrap_or_else(|| "us-east-1".into());
        let (source, keys) = find_keys(&profile)?;
        let agent = AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(60))
            .redirects(0)
            .max_idle_connections_per_host(16)
            .try_proxy_from_env(
                endpoint
                    .as_ref()
                    .is_none_or(|url| url.starts_with("https:")),
            )
            .build();
        Ok(Self {
            agent,
            region,
            bucket: bucket.into(),
            endpoint,
            source,
            keys: Mutex::new((keys, Instant::now())),
        })
    }

    /// What tells this storage from others.
    pub fn name(&self) -> String {
        let endpoint = self.endpoint.as_deref().unwrap_or("aws");
        format!("{endpoint} {}", self.bucket)
    }

    fn keys(&self) -> Result<Keys> {
        let mut keys = self.keys.lock().unwrap();
        if !matches!(self.source, Source::Fixed) && keys.1.elapsed() > Duration::from_secs(600) {
            *keys = (self.source.keys()?, Instant::now());
        }
        Ok(keys.0.clone())
    }

    /// Where the bucket is, and the start of the path there.
    fn address(&self) -> (String, String) {
        match &self.endpoint {
            Some(url) => {
                let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
                let (host, path) = match rest.split_once('/') {
                    Some((host, path)) => (host, format!("/{path}")),
                    None => (rest, String::new()),
                };
                (
                    format!("{scheme}://{host}"),
                    format!("{path}/{}", self.bucket),
                )
            }
            None => {
                let end = if self.region.starts_with("cn-") {
                    ".cn"
                } else {
                    ""
                };
                let host = format!("s3.{}.amazonaws.com{end}", self.region);
                // A certificate is not good for a name with more dots.
                if self.bucket.contains('.') {
                    (format!("https://{host}"), format!("/{}", self.bucket))
                } else {
                    (format!("https://{}.{host}", self.bucket), String::new())
                }
            }
        }
    }

    pub fn copy_source(&self, key: &str) -> String {
        encode(&format!("{}/{key}", self.bucket), true)
    }

    /// Asks, and asks again when it is worth it.
    pub fn request(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<std::result::Result<Response, Refused>> {
        let (origin, start) = self.address();
        let path = format!("{start}/{}", encode(key, true));
        let mut query: Vec<String> = query
            .iter()
            .map(|(name, value)| format!("{}={}", encode(name, false), encode(value, false)))
            .collect();
        query.sort();
        let query = query.join("&");
        let mut url = format!("{origin}{path}");
        if !query.is_empty() {
            url += &format!("?{query}");
        }
        let body_hash = hex(&Sha256::digest(body));
        let mut tried = 0;
        loop {
            let keys = self.keys()?;
            let host = origin.split_once("://").unwrap().1;
            let mut all: BTreeMap<String, String> = headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            let (day, time) = super::backup::utc(SystemTime::now());
            all.insert("host".into(), host.into());
            all.insert("x-amz-date".into(), format!("{day}T{time}Z"));
            all.insert("x-amz-content-sha256".into(), body_hash.clone());
            if let Some(token) = &keys.token {
                all.insert("x-amz-security-token".into(), token.clone());
            }
            let who = authorization(&keys, &self.region, method, &path, &query, &all);
            let mut request = self.agent.request(method, &url).set("authorization", &who);
            for (name, value) in all.iter().filter(|(name, _)| *name != "host") {
                request = request.set(name, value);
            }
            let answer = if body.is_empty() && method == "GET" || method == "HEAD" {
                request.call()
            } else {
                request.send_bytes(body)
            };
            tried += 1;
            let again = tried < TRIES;
            match answer {
                Ok(answer) if answer.status() < 300 => return Ok(Ok(answer)),
                Ok(answer) | Err(ureq::Error::Status(_, answer)) => {
                    let status = answer.status();
                    if !(again && (status >= 500 && status != 501 || status == 429)) {
                        let region = answer.header("x-amz-bucket-region").map(String::from);
                        let text = text(answer).unwrap_or_default();
                        return Ok(Err(Refused {
                            code: element(&text, "Code").unwrap_or_else(|| status.to_string()),
                            message: element(&text, "Message").unwrap_or_default(),
                            region,
                        }));
                    }
                }
                Err(e) if !again => bail!("the storage cannot be reached: {e}"),
                Err(_) => {}
            }
            std::thread::sleep(Duration::from_millis(100 << (2 * tried)));
        }
    }

    /// All objects whose keys start so. Finds out in which region the bucket is.
    pub fn list(&mut self, start: &str) -> Result<Vec<Object>> {
        let (mut found, mut next, mut moved) = (Vec::new(), None::<String>, false);
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", start)];
            if let Some(next) = &next {
                query.push(("continuation-token", next));
            }
            let answer = match self.request("GET", "", &query, &[], &[])? {
                Ok(answer) => text(answer)?,
                Err(Refused {
                    region: Some(region),
                    ..
                }) if !moved && region != self.region => {
                    self.region = region;
                    moved = true;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            for object in answer.split("<Contents>").skip(1) {
                let get = |name| element(object, name);
                let (Some(key), Some(size), Some(etag)) = (get("Key"), get("Size"), get("ETag"))
                else {
                    bail!("the storage gave a list that cannot be read");
                };
                let size = size.parse()?;
                found.push(Object { key, size, etag });
            }
            next = element(&answer, "NextContinuationToken");
            if next.is_none() {
                return Ok(found);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example in the documentation of S3, "Signature Calculations for the Authorization
    /// Header": GET Object.
    #[test]
    fn signs_as_documented() {
        let keys = Keys {
            id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            token: None,
        };
        let headers = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", &hex(&Sha256::digest(b""))),
            ("x-amz-date", "20130524T000000Z"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        let said = authorization(
            &keys,
            "us-east-1",
            "GET",
            "/test.txt",
            "",
            &BTreeMap::from(headers),
        );
        let right = "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41";
        assert!(said.ends_with(right), "{said}");
    }

    #[test]
    fn reads_and_writes_names() {
        assert_eq!(encode("a b/ü+", true), "a%20b/%C3%BC%2B");
        assert_eq!(encode("a/b", false), "a%2Fb");
        let xml = "<A><Key>a&amp;lt;b</Key><ETag>&quot;1&quot;</ETag></A>";
        assert_eq!(element(xml, "Key").unwrap(), "a&lt;b");
        assert_eq!(element(xml, "ETag").unwrap(), "\"1\"");
        assert_eq!(element(xml, "Size"), None);
    }
}
