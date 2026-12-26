//! Adds up an order. It receives an event such as
//! `{"items": [{"price": 5, "quantity": 2}]}` and answers with the total.

use serde_json::{json, Value};
use wstd::http::{Body, Error, Request, Response, StatusCode};

#[wstd::http_server]
async fn main(mut request: Request<Body>) -> Result<Response<Body>, Error> {
    let Ok(order) = serde_json::from_slice::<Value>(request.body_mut().contents().await?) else {
        // An event that can never be understood should not be sent again.
        return Ok(Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body("the order is not JSON\n".to_string().into())?);
    };
    let number = |item: &Value, field: &str| item[field].as_u64().unwrap_or(0);
    let total: u64 = order["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| number(item, "price") * number(item, "quantity"))
        .sum();
    Ok(Response::builder()
        .header("content-type", "application/json")
        .body((json!({ "total": total }).to_string() + "\n").into())?)
}
