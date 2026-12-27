# roundhouse

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

Runs functions. A function receives an HTTP request carrying a
[CloudEvent](https://cloudevents.io) and answers with an HTTP response.

> **Status: a first working version.** It runs WebAssembly functions, called over HTTP. It is not
> ready for real use: see [what is missing](#plan). The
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

## Calling a function

`/functions/<name>` calls a function, with any method. It sees what follows its name as the path:
`/functions/shop/orders/42?a=b` reaches `shop` as `/orders/42?a=b`. The `ce-*` headers are the
event's; roundhouse does not require them. It does not matter who calls:
[pointsman](https://github.com/marshalyard/pointsman) with a background event, gatehouse (planned)
with a client's request, or `curl`.

The caller gets the function's own response, or:

| Status | Why |
|---|---|
| 401 | the `Roundhouse-Token` header is missing or wrong |
| 404 | no such function |
| 408 | the request's body took over 30 seconds to arrive |
| 413 | the request is larger than `max_request_size` |
| 429 | as many calls are running as the function's `concurrency` or `max_concurrency` allows; `Retry-After` says when to try again |
| 500 | the function crashed, ran out of memory or did not answer |
| 502 | its response is larger than `max_response_size` |
| 504 | it ran longer than its `timeout` |

A call is stopped when its caller disconnects.

## Writing a function

A function is a WebAssembly component that exports `wasi:http/incoming-handler` 0.2. In Rust,
[wstd](https://crates.io/crates/wstd) makes one from an `async fn`.

Each call gets a fresh sandbox, and nothing is kept from one to the next. A function has no files
and only the environment variables in its own `env`. What it prints is logged under its name, up to
64 KiB a call.

It can send HTTP requests only to the addresses in its `allow_http`, such as
`https://api.example.com`. The scheme, host and port must all match, and there are no patterns. A
redirect is given to the function and not followed. One call has at most 10 requests open at once;
more wait. HTTPS works with public certificate authorities only, not with a private one.

Compiled functions are kept in `storage.path` and run without being checked again, so nobody but
roundhouse may write there. It refuses to start if the permissions let others.

## Plan

1. WebAssembly functions. Still missing: reloading the config, a clean shutdown, health and metrics
   endpoints, and an image.
2. Functions in containers, stopped when idle.
3. Packages of source in different languages.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
