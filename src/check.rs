//! Body checks, as the TypeScript routes' zod schemas did: each check adds a message; a route
//! answers 400 with them joined by "; " (or with its own message).

use serde_json::{Map, Value};

pub struct Check<'a> {
    pub body: &'a Map<String, Value>,
    pub problems: Vec<String>,
}

impl<'a> Check<'a> {
    pub fn new(body: &'a Value) -> Option<Self> {
        body.as_object().map(|body| Check { body, problems: vec![] })
    }

    fn bad(&mut self, key: &str, what: &str) {
        self.problems.push(format!("{key}: {what}"));
    }

    pub fn present(&self, key: &str) -> bool {
        self.body.get(key).is_some_and(|v| !v.is_null())
    }

    /// A string of `min..=max` characters (after trimming when `trim`). Missing: None (or a problem when `required`).
    pub fn string(&mut self, key: &str, required: bool, trim: bool, min: usize, max: usize) -> Option<String> {
        match self.body.get(key) {
            None | Some(Value::Null) => {
                if required {
                    self.bad(key, "required");
                }
                None
            }
            Some(Value::String(s)) => {
                let s = if trim { s.trim().to_string() } else { s.clone() };
                let n = s.chars().count();
                if n < min || n > max {
                    self.bad(key, &format!("must be {min}-{max} characters"));
                    return None;
                }
                Some(s)
            }
            _ => {
                self.bad(key, "must be text");
                None
            }
        }
    }

    pub fn number(&mut self, key: &str, required: bool, min: f64, max: f64, integer: bool) -> Option<f64> {
        match self.body.get(key) {
            None | Some(Value::Null) => {
                if required {
                    self.bad(key, "required");
                }
                None
            }
            Some(v) => match v.as_f64() {
                Some(n) if n >= min && n <= max && (!integer || n.fract() == 0.0) => Some(n),
                _ => {
                    self.bad(key, &format!("must be a{} number from {min} to {max}", if integer { "n integer" } else { "" }));
                    None
                }
            },
        }
    }

    pub fn boolean(&mut self, key: &str) -> Option<bool> {
        match self.body.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            _ => {
                self.bad(key, "must be true or false");
                None
            }
        }
    }

    pub fn one_of(&mut self, key: &str, options: &[&str]) -> Option<String> {
        match self.body.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if options.contains(&s.as_str()) => Some(s.clone()),
            _ => {
                self.bad(key, &format!("must be one of {}", options.join(", ")));
                None
            }
        }
    }

    pub fn push(&mut self, message: impl Into<String>) {
        self.problems.push(message.into());
    }

    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }

    pub fn message(&self) -> String {
        self.problems.join("; ")
    }
}

/// An https or http URL of at most `max` characters.
pub fn is_url(s: &str, max: usize) -> bool {
    s.len() <= max && url::Url::parse(s).is_ok_and(|u| u.scheme() == "https" || u.scheme() == "http")
}

pub fn is_hex_signature(s: &str) -> bool {
    s.len() > 2 && s.starts_with("0x") && s[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The token tax object (four.meme / Flap), as the create and launch routes accept it.
pub fn check_tax(c: &mut Check, key: &str) {
    let Some(t) = c.body.get(key).filter(|v| !v.is_null()) else { return };
    let Some(t) = t.as_object() else {
        c.push(format!("{key}: must be an object"));
        return;
    };
    let int = |k: &str, min: i64, max: i64| t.get(k).and_then(Value::as_i64).is_some_and(|n| (min..=max).contains(&n)) && t.get(k).and_then(Value::as_f64).is_some_and(|f| f.fract() == 0.0);
    let fee_ok = t.get("feeRate").and_then(Value::as_i64).is_some_and(|f| [1, 3, 5, 10].contains(&f));
    if !fee_ok || !int("recipientRate", 1, 100) || !int("burnRate", 0, 100) || !int("divideRate", 0, 100) || !int("liquidityRate", 0, 100) || !int("minSharing", 1, i64::MAX) {
        c.push(format!("{key}: feeRate must be 1, 3, 5 or 10, the rates whole percentages, minSharing a positive integer"));
    }
}
