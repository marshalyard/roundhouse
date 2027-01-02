//! Loading and validating the config file.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use http::Uri;
use serde::Deserialize;
use telegraph::config::{
    address, duration, parse, size, Check, LogbookFile, SignalboxFile, StationmasterFile,
    TracingFile,
};
pub use telegraph::config::{Errors, Logbook, Tracing};
use telegraph::guard::{component, Settings};
use telegraph::identity::Name;
use telegraph::tenant::{check_name, key, DEFAULT};

use crate::registry::{digits, Reference};

#[derive(Debug, Clone)]
pub struct Config {
    pub server: Server,
    pub storage: Storage,
    /// By their [`key`], as in `shop/resize`.
    pub functions: BTreeMap<String, Function>,
    /// Who asks it who may call. Without it, anyone with the token may, if one is set.
    pub stationmaster: Option<Settings>,
    /// Absent unless an endpoint is named.
    pub tracing: Option<Tracing>,
    /// Where the functions come from, if not from this file.
    pub signalbox: Option<Signalbox>,
    /// Where the lines of functions go, besides standard error.
    pub logbook: Option<Logbook>,
    /// What starts containers. Without it, no function can be one.
    pub turntable: Option<Turntable>,
}

/// The files behind which turntable and its gate are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turntable {
    pub socket: PathBuf,
    pub gate: PathBuf,
}

/// The server that says which functions there are, and what of this file holds for them too.
#[derive(Debug, Clone, PartialEq)]
pub struct Signalbox {
    /// Where it is, and what it signs with.
    pub server: telegraph::config::Signalbox,
    defaults: Limits,
    registries: BTreeMap<String, RegistryFile>,
    runs_containers: bool,
}

#[derive(Debug, Clone)]
pub struct Storage {
    /// Where compiled functions are kept, and code from a registry.
    pub path: PathBuf,
    /// How long either is kept after it was last used.
    pub compiled_ttl: Duration,
}

#[derive(Debug, Clone)]
pub struct Server {
    pub listen: std::net::SocketAddr,
    pub max_request_size: usize,
    pub max_response_size: usize,
    /// Calls at once, of all functions together.
    pub max_concurrency: u32,
    /// The most memory that a WebAssembly function may have for a call, in bytes.
    pub max_memory: usize,
    pub token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Function {
    pub source: Source,
    pub env: BTreeMap<String, String>,
    /// What `env` took from variables and files, which its log must not show.
    pub secrets: Vec<String>,
    /// How long one call may run.
    pub timeout: Duration,
    /// The most memory one call may use, in bytes, or for a container one instance.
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
    /// A WebAssembly component.
    Wasm(Code),
    /// A container image that answers HTTP.
    Container(Reference, Container),
}

/// What only a function in a container has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    /// Where it listens.
    pub port: u16,
    /// Calls at once in one instance.
    pub per_instance: u32,
    /// How long a call waits for an instance.
    pub start_timeout: Duration,
    /// How many calls wait at once.
    pub max_waiting: u32,
    /// How long an instance goes on without a call.
    pub idle_after: Duration,
    /// The most instances, from `concurrency` and `per_instance`.
    pub instances: u32,
    /// In place of the image's own, if there is one.
    pub command: Vec<String>,
}

/// Where the code of a function is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Code {
    File(PathBuf),
    Registry(Reference),
}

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
    functions: Option<BTreeMap<String, FunctionFile>>,
    #[serde(default)]
    tenants: BTreeMap<String, TenantFile>,
    #[serde(default)]
    registries: BTreeMap<String, RegistryFile>,
    stationmaster: Option<StationmasterFile>,
    #[serde(default)]
    tracing: TracingFile,
    signalbox: Option<SignalboxFile>,
    logbook: Option<LogbookFile>,
    turntable: Option<TurntableFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurntableFile {
    socket: Option<String>,
    gate: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TenantFile {
    functions: BTreeMap<String, FunctionFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryFile {
    #[serde(default)]
    plain_http: bool,
    sign_for: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerFile {
    listen: Option<String>,
    max_request_size: Option<String>,
    max_response_size: Option<String>,
    max_concurrency: Option<u32>,
    max_memory: Option<String>,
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
#[derive(Debug, Clone, Copy, PartialEq)]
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
    container: Option<ContainerFile>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContainerFile {
    port: Option<u16>,
    per_instance: Option<u32>,
    start_timeout: Option<String>,
    max_waiting: Option<u32>,
    idle_after: Option<String>,
    #[serde(default)]
    command: Vec<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RuntimeFile {
    Wasm,
    Container,
}

/// The most memory a WebAssembly function can address.
const MOST_MEMORY: usize = 4 << 30;
/// Room for functions that come later, unless the config says how much.
const ROOM: usize = 256 << 20;
/// The least that turntable gives a container.
const LEAST_CONTAINER: usize = 16 << 20;

/// Reads a config file's `text`. `env` looks up environment variables.
pub fn load(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, Errors> {
    let file: File = parse(text)?;
    let mut check = Check::new(env);

    let says_most = file.server.max_memory.is_some();
    let mut server = server(&mut check, file.server);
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
    let tracing = check.tracing(file.tracing);
    let builtin = Limits {
        timeout: Duration::from_secs(3),
        memory: 64 << 20,
        concurrency: 4,
    };
    let defaults = limits(&mut check, "defaults", file.defaults, builtin);
    let registries = file.registries;
    for (name, registry) in &registries {
        let at = format!("registries.{name}");
        if !is_host(name) {
            check.fail(
                &at,
                "is not a host such as goodshed.example or localhost:8070",
            );
        }
        let signed = registry.sign_for.as_deref();
        // Anyone else could use the token to pull the code of the tenant.
        if signed.is_some_and(|component| component != "goodshed") {
            check.fail(&format!("{at}.sign_for"), "can only be `goodshed`");
        } else if signed.is_some() && file.stationmaster.is_none() {
            let problem = "needs the `stationmaster` section";
            check.fail(&format!("{at}.sign_for"), problem);
        }
    }
    let turntable = file.turntable.map(|raw| {
        let mut path = |name: &str, raw, default: &str| {
            let at = format!("turntable.{name}");
            check.value(&at, raw, default.into(), |text| Ok(PathBuf::from(text)))
        };
        Turntable {
            socket: path("socket", raw.socket, "/run/turntable/turntable.sock"),
            gate: path("gate", raw.gate, "/run/turntable/gate.sock"),
        }
    });
    let runs_containers = turntable.is_some();
    let stationmaster = check.stationmaster(file.stationmaster);
    let is_told = file.signalbox.is_some();
    if is_told {
        if file.functions.is_some() || !file.tenants.is_empty() {
            let problem = "come from signalbox; remove `functions` and `tenants` here";
            check.fail("functions", problem);
        }
    } else if file.functions.is_none() && file.tenants.is_empty() {
        // None at all is fine, but not by accident: a reload would remove them all.
        check.fail("functions", "is missing; `functions: {}` means none yet");
    }
    let functions = file.functions.unwrap_or_default();
    let mut all = vec![(DEFAULT.to_string(), String::new(), functions)];
    for (tenant, file) in file.tenants {
        let at = format!("tenants.{tenant}");
        if tenant == DEFAULT {
            check.fail(&at, "its functions are those outside of `tenants`");
        }
        check.short_name(&at, &tenant);
        all.push((tenant, format!("{at}."), file.functions));
    }
    let mut functions = BTreeMap::new();
    for (tenant, at, raw) in all {
        for (name, raw) in raw {
            let at = format!("{at}functions.{name}");
            let whole = Whole {
                defaults,
                registries: &registries,
                runs_containers,
            };
            if let Some(function) = function(&mut check, &at, &name, raw, &whole) {
                let is_wasm = matches!(function.source, Source::Wasm(_));
                if says_most && is_wasm && function.memory > server.max_memory {
                    check.fail(&format!("{at}.memory"), "is more than server.max_memory");
                }
                functions.insert(key(&tenant, &name), function);
            }
        }
    }

    if file.signalbox.is_some() && defaults.memory > server.max_memory {
        check.fail("defaults.memory", "is more than server.max_memory");
    }
    let signalbox = check.signalbox(file.signalbox, stationmaster.is_some());
    let signalbox = signalbox.map(|server| Signalbox {
        server,
        defaults,
        registries,
        runs_containers,
    });

    if !says_most {
        // A larger function is fine then.
        let wasm = functions.values();
        let wasm = wasm.filter(|function| matches!(function.source, Source::Wasm(_)));
        let largest = wasm.map(|function| function.memory).max();
        server.max_memory = server.max_memory.max(largest.unwrap_or(0));
    }

    let logbook = file.logbook.and_then(|raw| check.logbook(raw));
    check.finish(Config {
        server,
        storage,
        functions,
        stationmaster,
        tracing,
        signalbox,
        logbook,
        turntable,
    })
}

impl Signalbox {
    /// Reads what signalbox says of the function `name`, and gives it with its [`key`]. It is checked as
    /// one of the file is, and more: signalbox takes it from someone who may change only their tenant.
    pub fn function(
        &self,
        name: &str,
        spec: &serde_json::Value,
        max_memory: usize,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(String, Function), String> {
        let (tenant, own) = named(name)?;
        let raw: FunctionFile =
            serde_json::from_value(spec.clone()).map_err(|problem| problem.to_string())?;
        let mut elsewhere = raw.component.iter().chain(&raw.allow_http);
        if elsewhere.any(|text| text.contains("${")) {
            return Err("`${…}` can only be used in env".into());
        }
        for (name, value) in &raw.env {
            own_variables(&tenant, value).map_err(|problem| format!("env.{name}: {problem}"))?;
        }
        let mut check = Check::new(env);
        let whole = Whole {
            defaults: self.defaults,
            registries: &self.registries,
            runs_containers: self.runs_containers,
        };
        let function = function(&mut check, "function", &own, raw, &whole);
        check.finish(()).map_err(|errors| errors.to_string())?;
        let function = function.ok_or("it cannot be read")?;
        // A path would be read from this machine.
        if matches!(function.source, Source::Wasm(Code::File(_))) {
            return Err("component: only code of a registry, by its digest".into());
        }
        let is_wasm = matches!(function.source, Source::Wasm(_));
        if is_wasm && function.memory > max_memory {
            return Err("memory: is more than server.max_memory of this roundhouse".into());
        }
        Ok((key(&tenant, &own), function))
    }
}

/// The tenant and the own name in the whole name of a function.
pub(crate) fn named(name: &str) -> Result<(String, String), String> {
    let wrong = || format!("`{name}` is not the name of a function");
    let whole: Name = name.parse().map_err(|_: String| wrong())?;
    let tenant = whole.tenant();
    let start = format!("roundhouse:{tenant}:function/");
    let own = whole.as_str().strip_prefix(&start).ok_or_else(wrong)?;
    check_name(own).map_err(|_| wrong())?;
    check_name(tenant).map_err(|_| wrong())?;
    Ok((tenant.into(), own.into()))
}

/// That every `${…}` names a variable that was set for this tenant: `TENANT_SHOP__…` for `shop`.
fn own_variables(tenant: &str, value: &str) -> Result<(), String> {
    let prefix = format!("TENANT_{}__", tenant.to_ascii_uppercase().replace('-', "_"));
    for part in value.split("${").skip(1) {
        let name = part.split_once('}').map(|(name, _)| name);
        let is_name = |name: &str| {
            let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            name.bytes().all(allowed)
        };
        let own = name.and_then(|name| name.strip_prefix(&prefix));
        if !own.is_some_and(|rest| !rest.is_empty() && is_name(rest)) {
            return Err(format!(
                "only variables that start with {prefix} can be used"
            ));
        }
    }
    Ok(())
}

/// What the `${…}` of `value` stand for, where `text` is `value` with them replaced.
fn taken(check: &mut Check, field: &str, value: &str, text: &str) -> Vec<String> {
    let names = value.split("${").skip(1);
    let names = names.filter_map(|part| part.split_once('}').map(|(name, _)| name));
    names
        .filter_map(|name| {
            if !name.starts_with("file:") {
                return check.text(field, &format!("${{{name}}}"));
            }
            // A file is not read a second time, as it may have changed. So it is known only when
            // it is the whole value.
            (value == format!("${{{name}}}")).then(|| text.to_string())
        })
        .collect()
}

fn server(check: &mut Check, raw: ServerFile) -> Server {
    let listen = check.value(
        "server.listen",
        raw.listen,
        std::net::SocketAddr::from(([0, 0, 0, 0], 8090)),
        address,
    );
    let token = raw
        .auth
        .and_then(|auth| check.token("server.auth.token", &auth.token));
    let max_concurrency = raw.max_concurrency.unwrap_or(16);
    if !(1..=1000).contains(&max_concurrency) {
        check.fail("server.max_concurrency", "must be from 1 to 1000");
    }
    let max_memory = check.value("server.max_memory", raw.max_memory, ROOM, bytes);
    if max_memory > MOST_MEMORY {
        check.fail("server.max_memory", "must be at most 4GiB");
    }
    Server {
        listen,
        max_request_size: check.value(
            "server.max_request_size",
            raw.max_request_size,
            64 << 10,
            bytes,
        ),
        max_response_size: check.value(
            "server.max_response_size",
            raw.max_response_size,
            1 << 20,
            bytes,
        ),
        max_concurrency,
        max_memory,
        token,
    }
}

fn limits(check: &mut Check, at: &str, raw: LimitsFile, base: Limits) -> Limits {
    let field = format!("{at}.timeout");
    let timeout = check.value(&field, raw.timeout, base.timeout, duration);
    if timeout.is_zero() {
        check.fail(&field, "must be longer than zero");
    }
    let field = format!("{at}.memory");
    let memory = check.value(&field, raw.memory, base.memory, bytes);
    let concurrency = raw.concurrency.unwrap_or(base.concurrency);
    if concurrency == 0 {
        check.fail(&format!("{at}.concurrency"), "must be at least 1");
    }
    Limits {
        timeout,
        memory,
        concurrency,
    }
}

fn origin(check: &mut Check, field: &str, raw: &str) -> Option<Origin> {
    let text = check.text(field, raw)?;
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
        check.fail(field, &problem);
    }
    origin
}

/// What the rest of the file says for every function.
struct Whole<'a> {
    defaults: Limits,
    registries: &'a BTreeMap<String, RegistryFile>,
    runs_containers: bool,
}

fn function(
    check: &mut Check,
    at: &str,
    name: &str,
    raw: FunctionFile,
    whole: &Whole,
) -> Option<Function> {
    check.short_name(at, name);
    let own = LimitsFile {
        timeout: raw.timeout,
        memory: raw.memory,
        concurrency: raw.concurrency,
    };
    let limits = limits(check, at, own, whole.defaults);
    let field = format!("{at}.allow_http");
    let allow_http = raw.allow_http.iter();
    let allow_http: Vec<_> = allow_http
        .filter_map(|raw| origin(check, &field, raw))
        .collect();
    let mut env = BTreeMap::new();
    let mut secrets = Vec::new();
    for (name, value) in raw.env {
        let field = format!("{at}.env.{name}");
        if name.is_empty() || name.contains(['=', '\0']) {
            check.fail(&field, "is not a name for a variable");
        }
        if let Some(text) = check.text(&field, &value) {
            secrets.extend(taken(check, &field, &value, &text));
            env.insert(name, text);
        }
    }
    let memory = format!("{at}.memory");
    match raw.runtime {
        RuntimeFile::Wasm => {
            if raw.container.is_some() {
                let problem = "is only for `runtime: container`";
                check.fail(&format!("{at}.container"), problem);
            }
            if limits.memory > MOST_MEMORY {
                check.fail(&memory, "must be at most 4GiB");
            }
        }
        RuntimeFile::Container => {
            if !whole.runs_containers {
                let problem = "needs the `turntable` section of roundhouse's config";
                check.fail(&format!("{at}.runtime"), problem);
            }
            if limits.memory < LEAST_CONTAINER {
                check.fail(&memory, "must be at least 16MiB for a container");
            }
            if !raw.allow_http.is_empty() {
                let problem = "is not possible for a container yet; it can reach nobody";
                check.fail(&format!("{at}.allow_http"), problem);
            }
            for name in env.keys() {
                let field = format!("{at}.env.{name}");
                let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
                if name == "PORT" {
                    check.fail(&field, "is set from `container.port`");
                } else if !name.bytes().all(plain) {
                    check.fail(&field, "can only have letters, digits and `_`");
                }
            }
        }
    }
    let field = format!("{at}.component");
    let Some(component) = raw.component else {
        let problem = match raw.runtime {
            RuntimeFile::Wasm => "the path of a component is needed, or its place in a registry",
            RuntimeFile::Container => "the place of an image in a registry is needed",
        };
        check.fail(&field, problem);
        return None;
    };
    let text = check.text(&field, &component)?;
    let code = code(&text, whole.registries);
    let code = code.map_err(|problem| check.fail(&field, &problem)).ok()?;
    let source = match (raw.runtime, code) {
        (RuntimeFile::Wasm, code) => Source::Wasm(code),
        (RuntimeFile::Container, Code::Registry(image)) => {
            let settings = raw.container.unwrap_or_default();
            Source::Container(image, container(check, at, settings, limits.concurrency))
        }
        (RuntimeFile::Container, Code::File(_)) => {
            let problem = "has to be an image in a registry with its digest, such as \
                           goodshed.example/shop/api@sha256:4b1d…";
            check.fail(&field, problem);
            return None;
        }
    };
    Some(Function {
        source,
        env,
        secrets,
        timeout: limits.timeout,
        memory: limits.memory,
        concurrency: limits.concurrency,
        allow_http,
    })
}

fn container(check: &mut Check, at: &str, raw: ContainerFile, concurrency: u32) -> Container {
    let mut time = |name: &str, raw, usual| {
        let field = format!("{at}.container.{name}");
        let time = check.value(&field, raw, Duration::from_secs(usual), duration);
        if time.is_zero() {
            check.fail(&field, "must be longer than zero");
        }
        time
    };
    let start_timeout = time("start_timeout", raw.start_timeout, 10);
    let idle_after = time("idle_after", raw.idle_after, 300);
    let per_instance = raw.per_instance.unwrap_or(1);
    let container = Container {
        port: raw.port.unwrap_or(8080),
        per_instance,
        start_timeout,
        idle_after,
        instances: concurrency.div_ceil(per_instance.max(1)),
        max_waiting: raw.max_waiting.unwrap_or(32),
        command: raw.command,
    };
    // The first call always waits, as nothing runs before it.
    for (name, value) in [
        ("port", u32::from(container.port)),
        ("per_instance", container.per_instance),
        ("max_waiting", container.max_waiting),
    ] {
        if value == 0 {
            check.fail(&format!("{at}.container.{name}"), "must be at least 1");
        }
    }
    container
}

/// A path, unless it names a registry of the config or has a digest.
fn code(text: &str, registries: &BTreeMap<String, RegistryFile>) -> Result<Code, String> {
    let first = text.split('/').next().unwrap_or_default();
    let (place, digest) = match text.rsplit_once('@') {
        Some((place, digest)) if !digest.contains('/') && digest.contains(':') => (place, digest),
        _ if registries.contains_key(first) => {
            return Err(format!(
                "`{text}` needs a digest, such as {first}/shop/resize@sha256:4b1d…; a tag could mean \
                 other code tomorrow"
            ));
        }
        _ => return Ok(Code::File(text.into())),
    };
    let wrong = || format!("`{text}` is not like goodshed.example/shop/resize@sha256:4b1d…");
    let digest = digits(digest).ok_or_else(|| format!("{}, with 64 digits", wrong()))?;
    let (registry, repository) = place.split_once('/').ok_or_else(wrong)?;
    let part = |part: &str| {
        let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b);
        let ends = |c: char| c.is_ascii_alphanumeric();
        part.bytes().all(allowed) && part.starts_with(ends) && part.ends_with(ends)
    };
    if !is_host(registry) || !repository.split('/').all(part) {
        return Err(wrong());
    }
    let settings = registries.get(registry);
    let audience = settings.and_then(|settings| settings.sign_for.as_deref());
    Ok(Code::Registry(Reference {
        registry: registry.into(),
        repository: repository.into(),
        digest: digest.into(),
        plain_http: settings.is_some_and(|settings| settings.plain_http),
        sign_for: audience.map(component).transpose()?,
    }))
}

/// A host, maybe with a port, and nothing that would make an address mean something else.
fn is_host(text: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-.:[]".contains(c);
    let authority = text.parse::<http::uri::Authority>();
    text.chars().all(plain) && authority.is_ok_and(|authority| !authority.host().is_empty())
}

fn bytes(text: &str) -> Result<usize, String> {
    usize::try_from(size(text)?).map_err(|_| "is too large".into())
}
