//! Fetches the code of functions from a registry, such as goodshed, and keeps it.
//!
//! Code is named by its digest and compared with it, whenever it is fetched or read. So neither the
//! registry nor the disk can give a function other code than the config says.

use std::fmt::{self, Display};
use std::sync::OnceLock;
use std::time::Duration;

use bytes::Bytes;
use http::header::ACCEPT;
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use serde::Deserialize;
use telegraph::client::{describe, http, Http};
use telegraph::identity::{Identity, Name, HEADER, SHORT};
use telegraph::tenant::parts;
use telegraph::warn;
use tokio::time::{sleep, timeout};

use crate::config::Storage;
use crate::kept::{sha256, Kept, Use};
use crate::runtime::about;

/// Images and lists of them, as the standard and Docker name them.
const IMAGES: &str = "application/vnd.oci.image.manifest.v1+json, \
                      application/vnd.oci.image.index.v1+json, \
                      application/vnd.docker.distribution.manifest.v2+json, \
                      application/vnd.docker.distribution.manifest.list.v2+json";
/// The second was used before the first was agreed on.
const WASM: [&str; 2] = [
    "application/wasm",
    "application/vnd.wasm.content.layer.v1+wasm",
];
/// The most bytes of an image, which is the document that lists its files.
const MOST_IMAGE: u64 = 4 << 20;
/// The most bytes of a WebAssembly component.
const MOST_WASM: u64 = 64 << 20;
/// The most of an answer that says why something was refused.
const MOST_REASON: u64 = 64 << 10;
/// Until the answer begins, and then between any two parts of it.
const SILENCE: Duration = Duration::from_secs(15);
/// For a whole file.
const LONGEST: Duration = Duration::from_secs(5 * 60);
/// Before it is tried again. Both may just have been started.
const WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// An image in a registry, such as `goodshed.example/shop/resize@sha256:4b1d…`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// With its port, if it is not the usual one.
    pub registry: String,
    pub repository: String,
    /// The hexadecimal digits of its SHA-256.
    pub digest: String,
    /// Without TLS.
    pub plain_http: bool,
    /// Who gets a token of the function. Whoever has one can use it there for a minute.
    pub sign_for: Option<Name>,
}

impl Display for Reference {
    fn fmt(&self, to: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (registry, repository, digest) = (&self.registry, &self.repository, &self.digest);
        write!(to, "{registry}/{repository}@sha256:{digest}")
    }
}

/// The digits of a digest.
pub fn digits(digest: &str) -> Option<&str> {
    let digits = digest.strip_prefix("sha256:")?;
    let good = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    (digits.len() == 64 && digits.bytes().all(good)).then_some(digits)
}

pub struct Fetcher {
    /// What was fetched, by digest and tenant. Without the tenant, one that knows the digest of
    /// another's code would get it from here, and the registry would not be asked.
    kept: Option<Kept>,
    /// Who signs for the functions.
    me: Option<Identity>,
    /// Made when it is needed, as reading the system's certificates takes a while.
    http: OnceLock<Result<(Http, bool), String>>,
}

/// Why something was not fetched.
enum Problem {
    /// It may be there when it is tried again.
    Passing(String),
    Final(String),
}

/// The parts of an image that matter here.
#[derive(Deserialize)]
struct Image {
    #[serde(default)]
    layers: Vec<Layer>,
    /// If it is a list of images for several processors.
    manifests: Option<Vec<Listed>>,
}

#[derive(Deserialize)]
struct Listed {
    digest: String,
    platform: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    os: String,
    architecture: String,
}

#[derive(Deserialize)]
struct Layer {
    #[serde(rename = "mediaType", default)]
    media_type: String,
    digest: String,
    size: u64,
}

impl Fetcher {
    /// Keeps what it fetches under `storage`, if there is one.
    pub fn new(storage: Option<&Storage>, me: Option<Identity>) -> Result<Self, String> {
        Ok(Self {
            kept: storage
                .map(|storage| Kept::open(storage, "code"))
                .transpose()?,
            me,
            http: OnceLock::new(),
        })
    }

    /// The WebAssembly component of `function`, which is named as in `shop/resize`, and what keeps
    /// its files from being removed.
    pub async fn wasm(
        &self,
        function: &str,
        from: &Reference,
    ) -> Result<(Vec<u8>, Vec<Use>), String> {
        let fetched = async {
            let mut used = Vec::new();
            let image = self.file(function, from, "manifests", &from.digest, None, &mut used);
            let layer = layer(&image.await?)?;
            let digest = digits(&layer.digest).ok_or("its code has no sha256 digest")?;
            let size = Some(layer.size);
            let code = self.file(function, from, "blobs", digest, size, &mut used);
            Ok((code.await?, used))
        };
        fetched
            .await
            .map_err(|problem: String| format!("{from}: {problem}"))
    }

    /// The digest of a container image for `architecture`, as Linux names it. The registry is asked in
    /// the name of `function`, so an answer shows that its tenant may read the image. The engine, which
    /// has one store for all tenants, could not tell.
    pub async fn image(
        &self,
        function: &str,
        from: &Reference,
        architecture: &str,
    ) -> Result<(String, Vec<Use>), String> {
        let found = async {
            let mut used = Vec::new();
            let image = self.file(function, from, "manifests", &from.digest, None, &mut used);
            let mut image = self::image(&image.await?)?;
            let mut digest = from.digest.clone();
            if let Some(list) = &image.manifests {
                digest = choose(list, architecture)?;
                let one = self.file(function, from, "manifests", &digest, None, &mut used);
                image = self::image(&one.await?)?;
            }
            if image.layers.iter().any(Layer::is_wasm) {
                return Err("this is WebAssembly, which `runtime: wasm` runs".into());
            }
            if image.layers.is_empty() {
                return Err("not an image that can run".into());
            }
            Ok((format!("sha256:{digest}"), used))
        };
        found
            .await
            .map_err(|problem: String| format!("{from}: {problem}"))
    }

    /// What the registry wants to see from `function`, if it wants a token. It lasts for a minute.
    pub fn token(&self, function: &str, from: &Reference) -> Result<Option<String>, String> {
        let audience = from.sign_for.as_ref();
        let token = audience.map(|audience| self.sign(function, audience));
        token.transpose()
    }

    pub fn tidy(&self) {
        if let Some(kept) = &self.kept {
            kept.tidy();
        }
    }

    /// A file by its digest, from the disk if it is there.
    async fn file(
        &self,
        function: &str,
        from: &Reference,
        kind: &str,
        digest: &str,
        size: Option<u64>,
        used: &mut Vec<Use>,
    ) -> Result<Vec<u8>, String> {
        let name = format!("{digest}.{}", parts(function).0);
        if let Some(kept) = &self.kept {
            let (path, by_us) = kept.path(&name);
            used.push(by_us);
            let there = tokio::task::block_in_place(|| {
                let bytes = std::fs::read(&path).ok()?;
                Some((sha256(&bytes) == digest, bytes))
            });
            match there {
                Some((true, bytes)) => return Ok(bytes),
                Some(_) => {
                    let about = about(function);
                    warn!(about: &about, "{} is damaged; fetching it", path.display());
                }
                None => {}
            }
        }
        let path = format!("/v2/{}/{kind}/sha256:{digest}", from.repository);
        let mut waits = WAITS.iter();
        let bytes = loop {
            let attempt = self.fetch(function, from, &path, size);
            let attempt = timeout(LONGEST, attempt).await;
            let late = |_| Err(Problem::Passing("it took too long".into()));
            match (attempt.unwrap_or_else(late), waits.next()) {
                (Ok(bytes), _) => break bytes,
                (Err(Problem::Passing(problem)), Some(wait)) => {
                    let about = about(function);
                    warn!(about: &about, "function `{function}`: {from}: {problem}; trying again");
                    sleep(*wait).await;
                }
                (Err(Problem::Passing(problem) | Problem::Final(problem)), _) => {
                    return Err(problem);
                }
            }
        };
        tokio::task::block_in_place(|| {
            if sha256(&bytes) != digest {
                return Err("the registry sent something else than its digest says".into());
            }
            if let Some(kept) = &self.kept {
                kept.write(&name, &bytes);
            }
            Ok(bytes)
        })
    }

    async fn fetch(
        &self,
        function: &str,
        from: &Reference,
        path: &str,
        size: Option<u64>,
    ) -> Result<Vec<u8>, Problem> {
        let made = || http(false).map_err(|problem| problem.to_string());
        let made = self.http.get_or_init(made).as_ref();
        let (http, trusts_any) = made.map_err(|problem| Problem::Final(problem.clone()))?;
        if !trusts_any && !from.plain_http {
            return Err(Problem::Final("no trusted certificates found".into()));
        }
        let scheme = if from.plain_http { "http" } else { "https" };
        let mut request = Request::get(format!("{scheme}://{}{path}", from.registry))
            .header(ACCEPT, format!("{IMAGES}, */*;q=0.1"))
            .body(Full::<Bytes>::default())
            .map_err(|problem| Problem::Final(problem.to_string()))?;
        if let Some(token) = self.token(function, from).map_err(Problem::Final)? {
            let token = HeaderValue::try_from(token);
            let token = token.map_err(|problem| Problem::Final(problem.to_string()))?;
            request.headers_mut().insert(HEADER, token);
        }
        let answer = timeout(SILENCE, http.request(request)).await;
        let answer = answer.map_err(|_| Problem::Passing("no answer in time".into()))?;
        let answer = answer.map_err(|problem| Problem::Passing(describe(&problem)))?;
        if answer.status() != StatusCode::OK {
            return Err(refused(answer, from.sign_for.is_some()).await);
        }
        let bytes = read(answer.into_body(), size.unwrap_or(MOST_IMAGE)).await?;
        if size.is_some_and(|size| size != bytes.len() as u64) {
            let text = "the code has another size than its image says";
            return Err(Problem::Final(text.into()));
        }
        Ok(bytes)
    }

    /// In the name of the function, so that the registry can tell the tenants apart.
    fn sign(&self, function: &str, audience: &Name) -> Result<String, String> {
        let me = self.me.as_ref();
        let me = me.ok_or("there is no key to sign with; `roundhouse run` makes one")?;
        let (tenant, name) = parts(function);
        let caller = format!("roundhouse:{tenant}:function/{name}").parse()?;
        Ok(me.token(&caller, &[audience], SHORT))
    }
}

impl Layer {
    fn is_wasm(&self) -> bool {
        WASM.contains(&self.media_type.as_str())
    }
}

fn image(bytes: &[u8]) -> Result<Image, String> {
    serde_json::from_slice(bytes).map_err(|problem| format!("not an image: {problem}"))
}

/// The digits of the image in `list` that runs on `architecture`.
fn choose(list: &[Listed], architecture: &str) -> Result<String, String> {
    let wanted = match architecture {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let of = |one: &Listed| {
        let platform = one.platform.as_ref()?;
        // What is no image, such as a signature, says `unknown`.
        (platform.os != "unknown").then(|| format!("{}/{}", platform.os, platform.architecture))
    };
    let wanted = format!("linux/{wanted}");
    if let Some(one) = list.iter().find(|one| of(one).as_ref() == Some(&wanted)) {
        let digits = digits(&one.digest).ok_or("its image has no sha256 digest")?;
        return Ok(digits.into());
    }
    let there: Vec<String> = list.iter().filter_map(of).collect();
    let there = there.join(", ");
    Err(format!("no image for {wanted}, only for {there}"))
}

/// The file with the code of an image.
fn layer(bytes: &[u8]) -> Result<Layer, String> {
    let image = image(bytes)?;
    let mut wasm = image.layers.into_iter().filter(Layer::is_wasm);
    let (Some(layer), None) = (wasm.next(), wasm.next()) else {
        return Err("not an image with one WebAssembly component".into());
    };
    if layer.size > MOST_WASM {
        let size = layer.size;
        return Err(format!(
            "its code has {size} bytes, and at most {MOST_WASM} are allowed"
        ));
    }
    Ok(layer)
}

async fn read(mut body: Incoming, most: u64) -> Result<Vec<u8>, Problem> {
    let mut all = Vec::new();
    loop {
        let frame = timeout(SILENCE, body.frame()).await;
        let frame = frame.map_err(|_| Problem::Passing("nothing arrived for too long".into()))?;
        let Some(frame) = frame else {
            return Ok(all);
        };
        let frame = frame.map_err(|problem| Problem::Passing(describe(&problem)))?;
        let Ok(bytes) = frame.into_data() else {
            continue;
        };
        if (all.len() + bytes.len()) as u64 > most {
            return Err(Problem::Final(format!("more than {most} bytes arrived")));
        }
        all.extend_from_slice(&bytes);
    }
}

/// What the registry says about it, in the words of the standard, if it does.
async fn refused(answer: Response<Incoming>, signed: bool) -> Problem {
    let status = answer.status();
    let body = read(answer.into_body(), MOST_REASON).await;
    let reason = body.ok().and_then(|body| {
        let body: serde_json::Value = serde_json::from_slice(&body).ok()?;
        let text = body["errors"][0]["message"].as_str()?;
        let plain = text.chars().filter(|c| !c.is_control()).take(300);
        Some(format!(": {}", plain.collect::<String>()))
    });
    let mut text = format!(
        "the registry answered {}{}",
        status.as_u16(),
        reason.unwrap_or_default()
    );
    match status {
        StatusCode::UNAUTHORIZED if signed => {
            text += " (is the key of this roundhouse registered with stationmaster?)";
        }
        StatusCode::UNAUTHORIZED => text += " (`sign_for` is not set for this registry)",
        _ if status.is_redirection() => text += "; redirects are not followed",
        _ => {}
    }
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        Problem::Passing(text)
    } else {
        Problem::Final(text)
    }
}
