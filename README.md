# roundhouse

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

Runs functions. A function receives an HTTP request carrying a
[CloudEvent](https://cloudevents.io) and answers with an HTTP response.

> **Status: early.** It runs WebAssembly functions and, [container
> images](#functions-in-containers). Settings may still change between `0.x` versions. The
> [design](https://marshalyard.github.io/docs/design/functions.html) covers the whole.

A roundhouse is the building in a rail yard where engines of different kinds are kept and sent out
to work.

## Try it

You need Rust 1.95 or newer. The [example](examples/order-total/src/main.rs) adds up an order.

```sh
rustup target add wasm32-wasip2
(cd examples/order-total && cargo build --release --target wasm32-wasip2)
cargo run --release -- run roundhouse.example.yaml
```

The first build takes a few minutes. Then, in another terminal:

```sh
curl http://localhost:8090/functions/order-total \
  -H 'ce-specversion: 1.0' -H 'ce-id: 1' -H 'ce-source: /shop' -H 'ce-type: order.created' \
  -H 'content-type: application/json' \
  -d '{"items":[{"price":5,"quantity":2},{"price":7,"quantity":1}]}'
```

```json
{"total":17}
```

`roundhouse check <config.yaml>` checks a config file and that its functions can run, and changes
nothing. [`roundhouse.example.yaml`](roundhouse.example.yaml) shows every setting.

## Run it in a container

The image is published for x86_64 and aarch64 to the GitHub container registry. Binaries for both
are on the [releases page](https://github.com/marshalyard/roundhouse/releases); they need glibc 2.36
or newer, such as Debian 12 or Ubuntu 24.04. A Raspberry Pi has not been tested yet.

```sh
docker run -p 8090:8090 --stop-timeout 30 \
  -v "$PWD/my-functions:/etc/roundhouse:ro" \
  -v roundhouse-data:/var/lib/roundhouse \
  ghcr.io/marshalyard/roundhouse:latest
```

`my-functions` holds `config.yaml` and the components that it names, as
`/etc/roundhouse/<name>.wasm`, unless they are in a [registry](#code-from-a-registry).

- The volume keeps compiled functions, so that later starts are faster, and code from a registry. If you use
  [stationmaster](#who-may-call), it also holds roundhouse's key; otherwise nothing is lost without it.
- It runs as user 65532, which must be able to read the files. It needs no capabilities, and works
  with `--read-only`.
- Stopping can take 25 seconds, so allow more than Docker's default of 10.
- Reload with `docker kill -s HUP <container>`.
- To build it yourself, run `docker build -t roundhouse .`.

## Calling a function

`/functions/<name>` calls a function, with any method. It sees what follows its name as the path:
`/functions/shop/orders/42?a=b` reaches `shop` as `/orders/42?a=b`. The `ce-*` headers are the
event's; roundhouse does not require them. It does not matter who calls:
[pointsman](https://github.com/marshalyard/pointsman) with a background event, gatehouse (planned)
with a client's request, or `curl`.

A function under `tenants` in the config is called at `/tenants/<tenant>/functions/<name>`. Those outside
belong to the tenant `default`, and have both addresses.

The caller gets the function's own response, or:

| Status | Why |
|---|---|
| 401 | the token is missing or not valid |
| 403 | [stationmaster](#who-may-call)'s policies do not let the caller, whether there is such a function or not |
| 404 | no such function |
| 408 | the request's body took over 30 seconds to arrive |
| 413 | the request is larger than `max_request_size` |
| 429 | as many calls are running as the function's `concurrency` or `max_concurrency` allows, or too many wait for its [container](#functions-in-containers); `Retry-After` says when to try again |
| 500 | the function crashed, ran out of memory or did not answer |
| 502 | its response is larger than `max_response_size` |
| 503 | no permissions were received from stationmaster yet, they are older than `max_age`, or a clock is wrong. With `not-started` as the reason: its container did not start, and `Retry-After` says when to try again |
| 504 | it ran longer than its `timeout` |

These also have the header `Roundhouse-Refused` with the reason in a word, such as `not-found`, `busy` or `crashed`. So a
caller can tell a `404` of roundhouse from one that the function gives. A function cannot send this header itself.

A call is stopped when its caller disconnects, unless it runs in a container, where nothing can stop it.

### Bit by bit

The response is held until the function has ended well, so that whoever gets a `200` knows that nothing failed after it. A caller
who would rather not wait sends `Roundhouse-Answer: stream`. Then status and headers come as soon as the function has set
them, and the body as it is written.

- **Something can still go wrong after the status.** The connection is then closed without the end that HTTP has, which a
  client notices. The function's log says why.
- **What goes wrong before it** is answered as above.
- The stream keeps the call's place, and the function's `timeout` covers all of it. `max_response_size` does not count, as
  nothing is held: if the caller reads slowly, the function waits.
- Answers without a body, such as to `HEAD`, are not affected.

## Who may call

Without `stationmaster` in the config, anyone who can reach roundhouse can call every function. A token
in `server.auth` limits that to those who send it as `Roundhouse-Token`.

With it, [stationmaster](https://github.com/marshalyard/stationmaster) decides about each caller and
function:

1. Set `stationmaster.url`, and `stationmaster.public_key` to the key that stationmaster prints when it
   starts.
2. Start roundhouse. It prints `stationmaster::component/roundhouse has the public key …`.
3. Register that key with `stationmaster apply`, as a
   [`Component`](https://github.com/marshalyard/stationmaster#connecting-a-component).
4. Give callers a policy that allows `roundhouse:CallFunction` on `roundhouse:<tenant>:function/<name>`. It
   can have the conditions `event.type`, `event.source` and `http.method`.

A caller signs a token with its own key and sends it as `Marshalyard-Token`. The function never sees it.
`Authorization` is left to the function.

- **It goes on while stationmaster is down,** with its copy of the permissions. That copy has no age limit
  unless you set `max_age`. A permission taken away in the meantime still works until then.
- **Register keys and policies before events are sent.** pointsman gives an event up on `401` and `403`.
- **To move over step by step,** keep `server.auth`. The old token is still accepted, and lets anyone who has
  it call everything. Remove it once `roundhouse_old_token_requests_total` stands still.
- `storage.path` now also holds roundhouse's private key, `identity.key`. If it is lost, register the new one.

pointsman signs its deliveries, and they need no policy. See [below](#with-pointsman).

## Code from a registry

`component` is the path of a file, or its place in a registry such as
[goodshed](https://github.com/marshalyard/goodshed), or any other that follows the
[OCI standard](https://github.com/opencontainers/distribution-spec). [ORAS](https://oras.land) can put it there:

```sh
stationmaster token --for goodshed | oras login goodshed.example -u token --password-stdin
oras push --artifact-type application/wasm goodshed.example/shop/resize:v1 resize.wasm:application/wasm
```

It prints the digest, which goes into the config:

```yaml
registries:
  goodshed.example: { sign_for: goodshed }
tenants:
  shop:
    functions:
      resize: { runtime: wasm, component: "goodshed.example/shop/resize@sha256:4b1d…" }
```

- **The digest is required,** as a tag could mean other code tomorrow. What arrives is compared with it.
- **`sign_for: goodshed`** sends a token in the name of the function, which goodshed lets read the code of its own
  tenant without a policy. It needs the `stationmaster` section, and roundhouse's key must be
  [registered](#who-may-call) first: until then roundhouse prints its key, says that the registry answered 401, and
  exits. Set it only for your own goodshed, as whoever gets a token can use it there for a minute.
- **Other registries** get no token or password, so they work only if anyone may read there.
- **`plain_http: true`** is for a registry without TLS. Use it only inside a network that you trust.
- **The code is kept** in `storage.path`, for each tenant. So functions start while the registry is down, and also
  after a policy that let them read the code was removed. A function whose code is not there yet stops the start, or
  has the reload refused, after four attempts over at least 7 seconds.
- A component can have up to 64 MiB. Redirects are not followed.

## Functions in containers

An image that answers HTTP can be a function, unchanged. [turntable](https://github.com/marshalyard/turntable) starts
it, and its gate passes the calls in, so roundhouse itself has no access to Docker:

```yaml
turntable: {}                   # its files are in /run/turntable, unless `socket` and `gate` say otherwise
registries:
  goodshed.example: { sign_for: goodshed }
functions:
  shop-api:
    runtime: container
    component: "goodshed.example/shop/api@sha256:9c1e…"
    memory: 256MiB              # of the whole instance
    timeout: 30s
    container:
      port: 8080                # where it listens; it also gets this as PORT
      per_instance: 20          # calls at once; 1 unless set
      start_timeout: 10s        # how long a call waits for it
      max_waiting: 32           # calls that wait at once; more get 429
      idle_after: 5m            # then an instance is stopped
      min_instances: 1          # kept although nobody calls; 0 unless set
      command: [serve]          # in place of the image's own
```

Everything before the first call is done when roundhouse starts: the registry is asked whether the function's tenant may
read the image, and turntable fetches it. If the image is a list for several processors, the one for this machine is
taken.

- **The first call starts an instance** and waits until it takes connections. More are started when calls wait, up to
  `concurrency` divided by `per_instance`. With 4 and 1, the defaults, that is four. So set `per_instance` if the
  application can do several things at once.
- **One that had no call for `idle_after` is stopped.** When nobody calls, nothing runs, and the next call waits for a
  start again. A longer time means fewer slow calls and more memory in use.
- **`min_instances` keeps some always warm,** so that the first call does not wait either. They cost their memory all the
  time, and `yard usage` shows it. It is a wish and not a promise: if there is no room, they give way to calls of other
  functions, and are tried again after a minute.
- **If turntable has no room,** the instance of any function that has been idle for the longest is stopped for the new
  one. One with calls never is.
- **`max_concurrency` counts calls that wait too,** of all functions together. With containers, raise it from 16.
- **It must listen on all addresses,** not only on `127.0.0.1`, which is a common default.
- **Waiting is not running.** `timeout` starts when the instance gets the call. A caller may have to wait for
  `start_timeout` and `timeout` together, so a destination in pointsman needs at least that.
- **One that does not start** is tried again after 1 second, then 2, up to a minute. Until then callers get `503` at once.
- **After a timeout it is replaced,** as it may go on with that call for good. Its other calls are finished first. If a
  caller leaves, the call goes on and keeps its place.
- **Memory lasts from one call to the next,** unlike with WebAssembly, and nothing else does: files can only be written
  in `/tmp`, which is memory too. Two functions never share an instance.
- **It can call only what is in its `allow_http`,** through turntable's gate, and only on the public internet. The gate is
  its proxy, and environment variables such as `HTTPS_PROXY` say so. A program that ignores them reaches nothing. What is
  refused is in the function's log. turntable 0.3.0 or later is needed for this.
- **If turntable is away,** WebAssembly functions go on. Those in containers answer `503`, and `/readyz` says why.
- **One roundhouse for each turntable.** A second one would end the instances of the first.

What it may not do is up to turntable, and so is the most memory of an instance: see
[its README](https://github.com/marshalyard/turntable#readme). `max_memory` is only for WebAssembly.

## With signalbox

[signalbox](https://github.com/marshalyard/signalbox) can say which functions there are, so that nobody has to write
them into this file and `yard apply` is enough:

```yaml
signalbox:
  url: https://signalbox:8050
  public_key: "77ab…"           # signalbox prints it when it starts
registries:                     # where the code is, as below
  goodshed:8070: { plain_http: true, sign_for: goodshed }
```

It needs the `stationmaster` section too, and `functions` and `tenants` must then be left out. roundhouse signs in with
the key that it has for stationmaster. Everything else in the file still holds, and `defaults` are for functions that
say nothing themselves.

- **A variable is the tenant's own.** `${API_KEY}` of a function in tenant `shop` is read from
  `TENANT_SHOP__API_KEY` in the environment of roundhouse. No other variable can be named, and no file.
- **Code comes from a registry,** named by its digest. A path on this machine is refused.
- **A WebAssembly function may use at most `server.max_memory`,** which is 256 MiB unless set.
- **Each function is fetched on its own,** so a slow registry holds up only what is in it. Until it is there,
  `yard` shows `pending`, and what ran before goes on.
- **It goes on while signalbox is down.** What it was told is kept in `storage.path`, and loaded before anything is
  answered after a restart.
- **A change of this file needs a restart,** and `SIGHUP` is refused.
- **signalbox is told how roundhouse is,** ready or not and which version, every 15 s. `yard status` shows it.
- **And what each function used:** calls, how many failed, how many were turned away as too many ran, and the run time.
  `yard usage` shows it. A call failed if it answered 5xx, crashed, ran too long or answered too much. What was not told
  before a crash, at most 15 s of it, is lost, so this is not for billing.
- **A function in containers** also has their processor time, and the memory that was kept for them, by their `memory` limit
  and for as long as they were there, with calls or without. The processor time is read every 10 s, so the last seconds of
  a container are missing.

## With pointsman

[pointsman](https://github.com/marshalyard/pointsman) stores an event, answers at once, and delivers
it to the function, trying again if that fails. With roundhouse running as above, and from the same
directory:

```sh
pointsman run examples/pointsman.yaml
```

```sh
curl -i http://localhost:8080/events \
  -H 'ce-specversion: 1.0' -H 'ce-id: 1' -H 'ce-source: /shop' -H 'ce-type: order.created' \
  -H 'content-type: application/json' \
  -d '{"items":[{"price":5,"quantity":2}]}'
```

pointsman answers `202`. What happens next depends on the status that it gets from roundhouse:

| Status | The event |
|---|---|
| 2xx | is done |
| 408, 429, 5xx, or no answer | is tried again, 25 times over about an hour unless set otherwise |
| anything else | goes to pointsman's dead letters at once, which nothing replays yet |

So a function that fails for a reason that may pass should crash or answer 5xx, and one that will
never accept the event should answer 4xx. Take care with these:

- **A function may run more than once for one event**, for instance if roundhouse stops during a call.
  Pass the event's `ce-source` and `ce-id` to the API you call, so that it can tell.
- **Set the destination's `concurrency`** to no more than the function's, which is 4 unless set.
  pointsman's own default is 32, and each `429` uses up one of the attempts.
- **Keep the destination's `timeout` longer** than the function's, or the event is sent again while the
  first call still runs.
- **If stationmaster decides who may call,** connect pointsman to it too, and set `sign_for: roundhouse` on the
  destination. This needs pointsman 0.4 or later. Before that, or with only a token in `server.auth`, add the
  header `Roundhouse-Token` to the destination.
- **Deploy a function before its route.** An event for an unknown function, or with a wrong token, is a
  dead letter.

## Writing a function

This is about WebAssembly; [containers](#functions-in-containers) are any image that answers HTTP.

A function is a WebAssembly component that exports `wasi:http/incoming-handler` 0.2. In Rust,
[wstd](https://crates.io/crates/wstd) makes one from an `async fn`.

Each call gets a fresh sandbox, and nothing is kept from one to the next. A function has no files
and only the environment variables in its own `env`. What it prints is [logged](#logs), up to
64 KiB a call.

It can send HTTP requests only to the addresses in its `allow_http`, such as
`https://api.example.com`. The scheme, host and port must all match, and there are no patterns. A
redirect is given to the function and not followed. One call has at most 10 requests open at once;
more wait. HTTPS works with the certificate authorities that the system trusts, as for registries.

**The host has to be on the public internet.** One that leads to this machine, its network or another
private one is refused, also if it is in `allow_http`, as whoever writes a function may not be who
owns the machine. The owner can make exceptions in `server.allow_internal`. This checks addresses: a
machine of yours that has a public one is as reachable as for everyone else. For functions in
containers, the same list is in turntable's config.

Compiled functions are kept in `storage.path` and run without being checked again, so nobody but
roundhouse may write there. It refuses to start if the permissions let others. One that has not been
used for `storage.compiled_ttl`, 7 days unless set, is removed, and so is code from a registry. What is loaded
always stays.

## Operating

- `GET /healthz` and `GET /readyz` answer `200` while roundhouse serves. It loads every function
  before it listens, so it is ready as soon as it answers. With `turntable` set, `/readyz` answers `503` while that or
  its gate is away, although WebAssembly functions go on.
- `GET /metrics` is in the Prometheus format. These three need no token, so limit who can reach them.
- On `SIGTERM` or `SIGINT` it refuses new callers, lets running calls finish and exits. After 25
  seconds, or a second signal, it cuts them off. pointsman sends such an event again.

| Metric | For each function |
|---|---|
| `roundhouse_calls_total` | calls, by `result`: `ok`, `error` (it answered 5xx), `crashed`, `timed_out`, `too_large`, `busy` (too many waited for its container), `not_started` or `cancelled` (the caller left) |
| `roundhouse_call_seconds` | how long calls ran, as a histogram, without the wait for a container |
| `roundhouse_call_peak_memory_bytes` | the most memory each call used, as a histogram; not for containers |
| `roundhouse_calls_running` | calls running now |
| `roundhouse_throttled_total` | calls answered `429` |
| `roundhouse_prepare_seconds` | how long it took to load |
| `roundhouse_instances` | its containers, by `state`: `starting`, `busy` or `idle` |
| `roundhouse_starts_total` | containers started, by `result`: `ok` or `failed` |
| `roundhouse_start_seconds_total` | how long the `ok` ones took together, until they took a connection |
| `roundhouse_calls_waiting` | calls that wait for a container now |
| `roundhouse_wait_seconds` | how long calls waited for one, as a histogram |

`roundhouse_refused_requests_total` counts requests that reached no function, by status. What a
function used is in the same numbers: calls, run time and memory, failed calls included. They start
again from zero when roundhouse restarts, and those about containers also when their function changes.

With stationmaster there are also:

| Metric | |
|---|---|
| `roundhouse_access_checks_total` | requests by `result`: `allowed`, `denied`, or `unknown` when the token was missing or not valid |
| `roundhouse_stationmaster_connected` | 1 while connected |
| `roundhouse_policies_age_seconds` | for how long the permissions may have been out of date |
| `roundhouse_policies_refused` | changes that this version could not read; update roundhouse |
| `roundhouse_old_token_requests_total` | requests let in with the old token |

`roundhouse_config_reloads_total` counts reloads by `result`, and `roundhouse_spans_total` counts
spans that were `exported` or `dropped`.

### Changing the config

Send `SIGHUP` to load the config again. Only functions that differ are loaded: those with other settings, or
whose component file has other contents. The others go on as they are, so changing one of many is quick.
Everything is loaded before anything changes: if one function cannot run, the reload is refused, the reason
is logged and the old config stays. `functions: {}` means that there are none yet; leaving it out is an error, so
that a file emptied by accident removes nothing. Calls that are running finish on what they started with, and
still count towards the limits.

A new `max_concurrency`, `max_memory` or `compiled_ttl` loads every function again, as the engine
reserves its room when it is made. Without `max_memory` there is room for functions of up to 256 MiB,
or for the largest one if that is more. So the first function above that also loads all of them again.

`server.listen`, `storage.path`, `stationmaster`, `signalbox`, `turntable` and `tracing` need a restart, and a reload that changes
them is refused. With `signalbox` every reload is. The environment of a running process cannot change, so rotate a secret with
`${file:/path}`. While old calls finish, both versions of a function are in memory.

### Tracing

With `tracing.endpoint` set, each call is a span in its caller's trace, or starts a new one. The
function receives a `traceparent` that names this span; passing it on to an API is up to the
function. A failed call has an error status, and a [log line](#logs) with the trace. A collector
that is down or slow costs spans, not calls. If a call had to wait for a container, that is a span `wait` below it, so a
slow start can be told from a slow function. An `https` collector needs a certificate that the system
trusts, so a private authority works once it is added there, or named in `SSL_CERT_FILE`.

## Logs

Each line that a function prints goes to standard error, with the time, the function, the call and its trace, and the
event's ID if the request had a `ce-id`:

```
2026-12-30T15:04:05.123Z roundhouse:shop:function/resize call=9f2c… trace=4bf9… event=A-1042: resized 3 images
2026-12-30T15:04:07.801Z roundhouse:shop:function/resize level=error call=a01b… trace=77d0…: stopped: it took too long
```

So `docker logs roundhouse | grep call=9f2c` shows one call. Every call has an ID and a trace ID, also with tracing
off. A level is only on roundhouse's own lines about a function.

A value that `env` took with `${NAME}`, or a file that is the whole value, shows as `***` if it has 8 characters or
more. It is no protection against a function that prints it in another form, such as in base64.

What a container prints has no call in it, as several may run at once, but it says which container wrote it, as
`instance=8c1d…`. An application that wants more can write the `traceparent` of the request into its line. More than 256 KiB in a minute are not shown.

With a logbook, the lines of functions and roundhouse's own go there too, where those whom a policy lets can search
them:

```yaml
logbook: { url: http://127.0.0.1:8030 }
```

roundhouse signs what it sends as itself, so logbook needs the same stationmaster. A call never waits for it. While it
is away, up to 4 MiB of lines wait, and the rest are only on standard error.

## Plan

1. WebAssembly functions. Working; still to be tested on a Raspberry Pi.
2. Functions in containers. Working, without calls out, which are next.
3. Packages of source in different languages.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
