//! JSON-RPC 2.0 as ACP uses it: reading one message from a line, and building the messages crab sends.

use serde_json::{Value, json};

/// The error code of a line that is not JSON.
pub(super) const PARSE_ERROR: i64 = -32700;
/// The error code of a message that is not a JSON-RPC request, notification or response.
pub(super) const INVALID_REQUEST: i64 = -32600;
/// The error code of a request for a method crab does not have.
pub(super) const METHOD_NOT_FOUND: i64 = -32601;
/// The error code of a request whose parameters are not what the method takes.
pub(super) const INVALID_PARAMS: i64 = -32602;
/// The error code of a request that failed inside crab.
pub(super) const INTERNAL_ERROR: i64 = -32603;
/// The error code ACP gives a request that needs the client to sign in first.
pub(super) const AUTH_REQUIRED: i64 = -32000;
/// The error code ACP gives a request that names something that does not exist, such as a session.
pub(super) const RESOURCE_NOT_FOUND: i64 = -32002;

/// A JSON-RPC error, as sent in a response.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RpcError {
    /// What kind of error it is, one of the codes above.
    pub(super) code: i64,
    /// What went wrong, in words.
    pub(super) message: String,
}

impl RpcError {
    /// An error with `code` and `message`.
    pub(super) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// An error saying the parameters of a request are wrong, because of `message`.
    pub(super) fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    /// An error saying the request failed inside crab, because of `message`.
    pub(super) fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }

    /// The error as the `error` member of a response.
    fn to_value(&self) -> Value {
        json!({ "code": self.code, "message": self.message })
    }
}

/// One message read from the client.
#[derive(Debug, PartialEq)]
pub(super) enum Incoming {
    /// A call that wants an answer under `id`.
    Request {
        /// The id the answer carries.
        id: Value,
        /// The method called.
        method: String,
        /// Its parameters, `null` when there are none.
        params: Value,
    },
    /// A call nobody answers.
    Notification {
        /// The method called.
        method: String,
        /// Its parameters, `null` when there are none.
        params: Value,
    },
    /// The answer to a request crab sent.
    Response {
        /// The id of the request answered.
        id: Value,
        /// The result, or the error the client answered with.
        outcome: Result<Value, RpcError>,
    },
}

/// Reads the message on `line`.
///
/// # Errors
///
/// Fails with the id to answer under (`null` when it cannot be told) and the error to answer with when the line is not JSON ([`PARSE_ERROR`]) or is JSON that is not a JSON-RPC 2.0 message ([`INVALID_REQUEST`]).
pub(super) fn parse(line: &str) -> Result<Incoming, (Value, RpcError)> {
    let value: Value = serde_json::from_str(line)
        .map_err(|error| (Value::Null, RpcError::new(PARSE_ERROR, error.to_string())))?;
    let invalid = |id: &Value, why: &str| (id.clone(), RpcError::new(INVALID_REQUEST, why));
    let Some(object) = value.as_object() else {
        return Err(invalid(&Value::Null, "a message is a JSON object"));
    };
    let id = object.get("id").cloned();
    let echo = id.clone().unwrap_or(Value::Null);
    if object.get("jsonrpc") != Some(&json!("2.0")) {
        return Err(invalid(&echo, "jsonrpc must be \"2.0\""));
    }
    if !matches!(
        id,
        None | Some(Value::Null | Value::String(_) | Value::Number(_))
    ) {
        return Err(invalid(&Value::Null, "id is a string, a number or null"));
    }
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    if let Some(method) = object.get("method") {
        let Some(method) = method.as_str() else {
            return Err(invalid(&echo, "method is a string"));
        };
        let method = method.to_owned();
        return Ok(match id {
            Some(id) => Incoming::Request { id, method, params },
            None => Incoming::Notification { method, params },
        });
    }
    let Some(id) = id else {
        return Err(invalid(&echo, "a message has a method or an id"));
    };
    if let Some(error) = object.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(INTERNAL_ERROR);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the client answered with an error");
        return Ok(Incoming::Response {
            id,
            outcome: Err(RpcError::new(code, message)),
        });
    }
    match object.get("result") {
        Some(result) => Ok(Incoming::Response {
            id,
            outcome: Ok(result.clone()),
        }),
        None => Err(invalid(&echo, "a response has a result or an error")),
    }
}

/// The response to the request `id`: `result`, or the error.
pub(super) fn response(id: &Value, outcome: Result<Value, RpcError>) -> Value {
    match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error.to_value() }),
    }
}

/// A request crab sends the client, under `id`.
pub(super) fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// A notification crab sends the client.
pub(super) fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The id and code of the error `line` is refused with.
    fn refused(line: &str) -> (Value, i64) {
        let (id, error) = parse(line).unwrap_err();
        (id, error.code)
    }

    /// Requests, notifications and both kinds of response are told apart.
    #[test]
    fn the_four_kinds_of_message_are_read() {
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"a":1}}"#).unwrap(),
            Incoming::Request {
                id: json!(1),
                method: "initialize".to_owned(),
                params: json!({"a":1})
            }
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","method":"session/cancel"}"#).unwrap(),
            Incoming::Notification {
                method: "session/cancel".to_owned(),
                params: Value::Null
            }
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":"a","result":{"ok":true}}"#).unwrap(),
            Incoming::Response {
                id: json!("a"),
                outcome: Ok(json!({"ok":true}))
            }
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-1,"message":"no"}}"#).unwrap(),
            Incoming::Response {
                id: json!(2),
                outcome: Err(RpcError::new(-1, "no"))
            }
        );
    }

    /// Text that is not JSON is a parse error, and JSON that is not a message is an invalid request that keeps the id when it has one.
    #[test]
    fn malformed_lines_are_refused_with_the_right_code() {
        assert_eq!(refused("{nope"), (Value::Null, PARSE_ERROR));
        assert_eq!(refused("[1]"), (Value::Null, INVALID_REQUEST));
        assert_eq!(
            refused(r#"{"id":4,"method":"x"}"#),
            (json!(4), INVALID_REQUEST)
        );
        assert_eq!(
            refused(r#"{"jsonrpc":"2.0","id":5,"method":7}"#),
            (json!(5), INVALID_REQUEST)
        );
        assert_eq!(
            refused(r#"{"jsonrpc":"2.0","id":{"a":1},"method":"x"}"#),
            (Value::Null, INVALID_REQUEST)
        );
        assert_eq!(
            refused(r#"{"jsonrpc":"2.0"}"#),
            (Value::Null, INVALID_REQUEST)
        );
        assert_eq!(
            refused(r#"{"jsonrpc":"2.0","id":6}"#),
            (json!(6), INVALID_REQUEST)
        );
    }

    /// A response carries either the result or the error, never both.
    #[test]
    fn responses_are_built_whole() {
        assert_eq!(
            response(&json!(1), Ok(json!({}))),
            json!({"jsonrpc":"2.0","id":1,"result":{}})
        );
        assert_eq!(
            response(&json!(null), Err(RpcError::new(METHOD_NOT_FOUND, "no"))),
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32601,"message":"no"}})
        );
    }
}
