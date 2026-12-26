//! A function that ends without answering, or never starts if `LOOP` is set.

use wasip2::http::types::{IncomingRequest, ResponseOutparam};

struct Silent;

impl wasip2::exports::http::incoming_handler::Guest for Silent {
    fn handle(_request: IncomingRequest, respond: ResponseOutparam) {
        std::mem::forget(respond);
    }
}

wasip2::http::proxy::export!(Silent);

/// Runs while the function is started, before any call.
#[used]
#[link_section = ".init_array"]
static START: extern "C" fn() = {
    extern "C" fn start() {
        while std::env::var_os("LOOP").is_some() {}
    }
    start
};
