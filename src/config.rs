//! Loading and validating the config file.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use http::Uri;
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct Config {
    pub server: Server,
    pub storage: Storage,
    pub functions: BTreeMap<String, Function>,
    /// Absent unless an endpoint is named.
    pub tracing: Option<Tracing>,
}

#[derive(Debug, Clone)]
pub struct Storage {
    /// Where compiled functions are kept.
    pub path: PathBuf,
    /// How long a compiled function is kept after it was last used.
    pub compiled_ttl: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tracing {
    pub endpoint: Uri,
    /// The share of new traces that are recorded, from 0 to 1.
    pub sample: f64,
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Server {
    pub listen: std::net::SocketAddr,
    pub max_request_size: usize,
    pub max_response_size: usize,
    /// Calls at once, of all functions together.
    pub max_concurrency: u32,
    pub token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Function {
    pub source: Source,
    pub env: BTreeMap<String, String>,
    /// How long one call may run.
    pub timeout: Duration,
    /// The most memory one call may use, in bytes.
    pub memory: usize,
    /// Calls at once.
    pub concurrency: u32,
    /// Where it may send HTTP requests.
    pub allow_http: Vec<Origin>,
}

/// The part of a URL that says which server it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    https: bool,
    host: String,
    port: u16,
}

impl Origin {
    /// `None` if `uri` is not a plain `http` or `https` address.
    pub fn of(uri: &Uri) -> Option<Self> {
        let https = match uri.scheme_str()? {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        let authority = uri.authority()?;
        // `a@b` is for `b`, but not everything that reads it may agree.
        if authority.as_str().contains('@') {
            return None;
        }
        Some(Self {
            https,
            host: authority.host().to_ascii_lowercase(),
            port: authority.port_u16().unwrap_or(if https { 443 } else { 80 }),
        })
    }
}

/// What to run, and so which runtime runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The path of a WebAssembly component.
    Wasm(PathBuf),
}

/// Everything that is wrong with a config file.
#[derive(Debug)]
pub struct Errors(pub Vec<String>);

impl std::fmt::Display for Errors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("\n"))
    }
}

impl std::error::Error for Errors {}

// The file as written, before checking.

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    server: ServerFile,
    #[serde(default)]
    storage: StorageFile,
    #[serde(default)]
    defaults: LimitsFile,
    functions: BTreeMap<String, FunctionFile>,
    tracing: Option<TracingFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TracingFile {
    endpoint: Option<String>,
    sample: Option<f64>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerFile {
    listen: Option<String>,
    max_request_size: Option<String>,
    max_response_size: Option<String>,
    max_concurrency: Option<u32>,
    auth: Option<AuthFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthFile {
    token: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageFile {
    path: Option<String>,
    compiled_ttl: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsFile {
    timeout: Option<String>,
    memory: Option<String>,
    concurrency: Option<u32>,
}

/// What `defaults` and then a function may set.
#[derive(Clone, Copy)]
struct Limits {
    timeout: Duration,
    memory: usize,
    concurrency: u32,
}

// `LimitsFile` is not flattened into this, as that would let unknown fields through.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FunctionFile {
    runtime: RuntimeFile,
    component: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    allow_http: Vec<String>,
    timeout: Option<String>,
    memory: Option<String>,
    concurrency: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RuntimeFile {
    Wasm,
}

/// The most memory a WebAssembly function can address.
const MOST_MEMORY: usize = 4 << 30;

/// Reads a config file's `text`. `env` looks up environment variables.
pub fn load(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, Errors> {
    // Snippets would quote the file, which may hold secrets.
    let options = serde_saphyr::options! { with_snippet: false };
    let file: File = serde_saphyr::from_str_with_options(text, options)
        .map_err(|error| Errors(vec![error.to_string()]))?;
    let mut check = Check {
        env,
        errors: Vec::new(),
    };

    let server = check.server(file.server);
    let storage = Storage {
        path: check.value(
            "storage.path",
            file.storage.path,
            "/var/lib/roundhouse".into(),
            |text| Ok(PathBuf::from(text)),
        ),
        compiled_ttl: check.value(
            "storage.compiled_ttl",
            file.storage.compiled_ttl,
            Duration::from_secs(7 * 86_400),
            duration,
        ),
    };
    let tracing = file.tracing.and_then(|raw| check.tracing(raw));
    let builtin = Limits {
        timeout: Duration::from_secs(3),
        memory: 64 << 20,
        concurrency: 4,
    };
    let defaults = check.limits("defaults", file.defaults, builtin);
    if file.functions.is_empty() {
        check.fail("functions", "at least one function is needed");
    }
    let functions = file
        .functions
        .into_iter()
        .filter_map(|(name, raw)| {
            let function = check.function(&name, raw, defaults)?;
            Some((name, function))
        })
        .collect();

    if check.errors.is_empty() {
        Ok(Config {
            server,
            storage,
            functions,
            tracing,
        })
    } else {
        Err(Errors(check.errors))
    }
}

struct Check<'a> {
    env: &'a dyn Fn(&str) -> Option<String>,
    errors: Vec<String>,
}

impl Check<'_> {
    fn fail(&mut self, field: &str, problem: &str) {
        self.errors.push(format!("{field}: {problem}"));
    }

    /// `value` with every `${...}` replaced. Replacements are not expanded again.
    fn text(&mut self, field: &str, value: &str) -> Option<String> {
        match interpolate(value, self.env) {
            Ok(text) => Some(text),
            Err(problem) => {
                self.fail(field, &problem);
                None
            }
        }
    }

    /// Reads an optional value with `parse`, giving `default` when it is absent.
    fn value<T>(
        &mut self,
        field: &str,
        value: Option<String>,
        default: T,
        parse: impl Fn(&str) -> Result<T, String>,
    ) -> T {
        let Some(raw) = value else { return default };
        let Some(text) = self.text(field, &raw) else {
            return default;
        };
        parse(&text).unwrap_or_else(|problem| {
            // What a variable held may be a secret, so the file's own text is shown instead.
            self.fail(field, &format!("`{raw}` {problem}"));
            default
        })
    }

    fn server(&mut self, raw: ServerFile) -> Server {
        let listen = self.value(
            "server.listen",
            raw.listen,
            std::net::SocketAddr::from(([0, 0, 0, 0], 8090)),
            |text| {
                text.parse()
                    .map_err(|_| "is not an address and port".into())
            },
        );
        let token = raw.auth.and_then(|auth| {
            let token = self.text("server.auth.token", &auth.token)?;
            if token.is_empty() {
                self.fail("server.auth.token", "must not be empty");
            }
            Some(token)
        });
        let max_concurrency = raw.max_concurrency.unwrap_or(16);
        if !(1..=1000).contains(&max_concurrency) {
            self.fail("server.max_concurrency", "must be from 1 to 1000");
        }
        Server {
            listen,
            max_request_size: self.value(
                "server.max_request_size",
                raw.max_request_size,
                64 << 10,
                size,
            ),
            max_response_size: self.value(
                "server.max_response_size",
                raw.max_response_size,
                1 << 20,
                size,
            ),
            max_concurrency,
            token,
        }
    }

    fn tracing(&mut self, raw: TracingFile) -> Option<Tracing> {
        let sample = raw.sample.unwrap_or(0.1);
        if !(0.0..=1.0).contains(&sample) {
            self.fail("tracing.sample", "must be from 0 to 1");
        }
        let mut headers = BTreeMap::new();
        for (name, value) in raw.headers {
            let field = format!("tracing.headers.{name}");
            let Some(value) = self.text(&field, &value) else {
                continue;
            };
            let name_ok = http::HeaderName::try_from(&name).is_ok();
            if !name_ok || http::HeaderValue::from_str(&value).is_err() {
                self.fail(&field, "is not a valid header");
            }
            headers.insert(name, value);
        }
        let Some(raw) = raw.endpoint else {
            self.fail("tracing.endpoint", "the address of a collector is needed");
            return None;
        };
        let endpoint = self.text("tracing.endpoint", &raw)?.parse().ok();
        let endpoint = endpoint.filter(|uri| Origin::of(uri).is_some());
        if endpoint.is_none() {
            let problem = format!("`{raw}` is not an http or https URL");
            self.fail("tracing.endpoint", &problem);
        }
        Some(Tracing {
            endpoint: endpoint?,
            sample,
            headers,
        })
    }

    fn limits(&mut self, at: &str, raw: LimitsFile, base: Limits) -> Limits {
        let field = format!("{at}.timeout");
        let timeout = self.value(&field, raw.timeout, base.timeout, duration);
        if timeout.is_zero() {
            self.fail(&field, "must be longer than zero");
        }
        let field = format!("{at}.memory");
        let memory = self.value(&field, raw.memory, base.memory, size);
        if memory > MOST_MEMORY {
            self.fail(&field, "must be at most 4GiB");
        }
        let concurrency = raw.concurrency.unwrap_or(base.concurrency);
        if concurrency == 0 {
            self.fail(&format!("{at}.concurrency"), "must be at least 1");
        }
        Limits {
            timeout,
            memory,
            concurrency,
        }
    }

    fn origin(&mut self, field: &str, raw: &str) -> Option<Origin> {
        let text = self.text(field, raw)?;
        let uri: Option<Uri> = text.parse().ok();
        let origin = uri.and_then(|uri| {
            let origin = Origin::of(&uri)?;
            // A path or a pattern would look like it limits or widens what is allowed.
            let plain = |c: char| c.is_ascii_alphanumeric() || "-._:[]".contains(c);
            let whole = uri.path() == "/" && uri.query().is_none();
            (whole && origin.host.chars().all(plain)).then_some(origin)
        });
        if origin.is_none() {
            let problem = format!("`{raw}` is not an address such as https://api.example.com");
            self.fail(field, &problem);
        }
        origin
    }

    fn function(&mut self, name: &str, raw: FunctionFile, defaults: Limits) -> Option<Function> {
        let at = format!("functions.{name}");
        // Names are part of an address, and may have to name a host or a container one day.
        let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if !(1..=63).contains(&name.len()) || !name.chars().all(valid) {
            let problem = "a name is up to 63 lowercase letters, digits and `-`";
            self.fail(&at, problem);
        }
        let limits = LimitsFile {
            timeout: raw.timeout,
            memory: raw.memory,
            concurrency: raw.concurrency,
        };
        let limits = self.limits(&at, limits, defaults);
        let field = format!("{at}.allow_http");
        let allow_http = raw.allow_http.iter();
        let allow_http = allow_http
            .filter_map(|raw| self.origin(&field, raw))
            .collect();
        let mut env = BTreeMap::new();
        for (name, value) in raw.env {
            let field = format!("{at}.env.{name}");
            if name.is_empty() || name.contains(['=', '\0']) {
                self.fail(&field, "is not a name for a variable");
            }
            if let Some(value) = self.text(&field, &value) {
                env.insert(name, value);
            }
        }
        let source = match raw.runtime {
            RuntimeFile::Wasm => {
                let field = format!("{at}.component");
                let Some(path) = raw.component else {
                    self.fail(&field, "the path of a component is needed");
                    return None;
                };
                Source::Wasm(self.text(&field, &path)?.into())
            }
        };
        Some(Function {
            source,
            env,
            timeout: limits.timeout,
            memory: limits.memory,
            concurrency: limits.concurrency,
            allow_http,
        })
    }
}

/// Replaces `${NAME}` with a variable and `${file:/path}` with the contents of a file.
fn interpolate(value: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let (name, after) = rest[start + 2..]
            .split_once('}')
            .ok_or("`${` is never closed")?;
        match name.strip_prefix("file:") {
            Some(path) => {
                let contents = std::fs::read_to_string(path)
                    .map_err(|problem| format!("cannot read `{path}`: {problem}"))?;
                out.push_str(contents.trim_end_matches(['\r', '\n']));
            }
            None => out.push_str(&env(name).ok_or_else(|| format!("`{name}` is not set"))?),
        }
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

/// A number followed by `ms`, `s`, `m`, `h` or `d`.
fn duration(text: &str) -> Result<Duration, String> {
    let units = [
        ("ms", 1),
        ("s", 1000),
        ("m", 60_000),
        ("h", 3_600_000),
        ("d", 86_400_000),
    ];
    with_unit(text, &units)
        .map(Duration::from_millis)
        .ok_or_else(|| "is not a duration such as 500ms, 5s or 7d".into())
}

/// A positive number followed by `B`, `KiB`, `MiB` or `GiB`.
fn size(text: &str) -> Result<usize, String> {
    let units = [
        ("B", 1),
        ("KiB", 1 << 10),
        ("MiB", 1 << 20),
        ("GiB", 1 << 30),
    ];
    with_unit(text, &units)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| "is not a size such as 64KiB or 2GiB".into())
}

fn with_unit(text: &str, units: &[(&str, u64)]) -> Option<u64> {
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(digits);
    let (_, scale) = units.iter().find(|(name, _)| *name == unit)?;
    number.parse::<u64>().ok()?.checked_mul(*scale)
}
