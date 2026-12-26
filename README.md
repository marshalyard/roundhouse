# roundhouse

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

Runs functions. A function receives an HTTP request carrying a
[CloudEvent](https://cloudevents.io) and answers with an HTTP response.

> **Status: nothing is built yet.** The
> [design](https://marshalyard.github.io/docs/design/functions.html) is written, and
> [Wasmtime has been measured](https://marshalyard.github.io/docs/design/functions.html#measured)
> for it.

A roundhouse is the building in a rail yard where engines of different kinds are kept and sent out
to work.

## Plan

1. WebAssembly functions, each call in a fresh sandbox with limits on time, memory, concurrency and
   the hosts it may call.
2. Functions in containers, stopped when idle.
3. Packages of source in different languages.

It will work alone from its own config file, or behind
[pointsman](https://github.com/marshalyard/pointsman), which delivers events to it.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
