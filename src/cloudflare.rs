// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Cloudflare's DNS through its API, with a token that only has Zone:Read and DNS:Edit. The
//! token is only held in memory here, and no error repeats it.

use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

use serde_json::{Value, json};

use crate::dns::{How, Op, Provider, Record, Refused, Target, Zone};
use crate::doctor::http::Client;
use crate::doctor::sources::{Failure, Http, Request};
use crate::npm::clean;
use crate::{Error, Result};

/// The comment of the records that we made.
pub const MARK: &str = "harmony-deploy";

const HOST: &str = "api.cloudflare.com";
const BASE: &str = "/client/v4";
const PATIENCE: Duration = Duration::from_secs(30);
const LIMIT: usize = 4 * 1024 * 1024;

pub struct Cloudflare {
    https: bool,
    host: String,
    to: Vec<SocketAddr>,
    base: String,
    token: String,
    http: Client,
}

/// Takes what was typed or read as a token. No message repeats it.
pub fn check_token(token: &str) -> Result<String> {
    let token = token.trim();
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
        return Err(Error("That is no API token.".into()));
    }
    let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    if token.starts_with("cfk_") || (37..=45).contains(&token.len()) && token.chars().all(hex) {
        return Err(Error(
            "That looks like the global API key, which can do everything with your account and \
             is not taken. Make an API token with Zone:Read and DNS:Edit for the one zone."
                .into(),
        ));
    }
    Ok(token.to_owned())
}

impl Cloudflare {
    /// `elsewhere` is an API on this machine instead of Cloudflare's, for tests:
    /// `http://127.0.0.1:1234/client/v4`. Nothing else is taken: the token goes there.
    pub fn new(token: String, elsewhere: Option<&str>) -> Result<Self> {
        let (https, host, to, base) = match elsewhere {
            None => {
                let to = (HOST, 443)
                    .to_socket_addrs()
                    .map_err(|e| Error(format!("{HOST} has no address here: {e}")))?
                    .collect();
                (true, HOST.to_owned(), to, BASE.to_owned())
            }
            Some(url) => {
                let local = url.strip_prefix("http://").and_then(|rest| {
                    let (authority, path) = rest.split_at(rest.find('/')?);
                    let to: SocketAddr = authority.parse().ok()?;
                    to.ip()
                        .is_loopback()
                        .then(|| (authority.to_owned(), to, path.to_owned()))
                });
                let (host, to, base) = local.ok_or_else(|| {
                    Error("HARMONY_DEPLOY_CLOUDFLARE_API may only name this machine.".into())
                })?;
                (false, host, vec![to], base)
            }
        };
        Ok(Self {
            https,
            host,
            to,
            base,
            token,
            http: Client::new(None, Vec::new())?.patient(PATIENCE, LIMIT),
        })
    }

    fn call(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> std::result::Result<Value, Refused> {
        let request = Request {
            https: self.https,
            host: self.host.clone(),
            to: self.to.clone(),
            method,
            path: format!("{}/{path}", self.base),
            headers: vec![
                ("Content-Type", "application/json".to_owned()),
                ("Authorization", format!("Bearer {}", self.token)),
            ],
            body: body.map(Value::to_string).unwrap_or_default(),
        };
        let lost = |why: String| Refused {
            how: How::Lost,
            why: self.hide(&why),
        };
        let response = self.http.request(&request).map_err(|f| {
            lost(match f {
                Failure::Connect(e) => format!("Cloudflare does not answer ({e})"),
                Failure::Certificate(_, e) => {
                    format!("Cloudflare's HTTPS certificate is not accepted: {e}")
                }
                Failure::Other(e) => format!("The connection to Cloudflare broke off ({e})"),
            })
        })?;
        let status = response.status;
        if (300..400).contains(&status) {
            return Err(Refused {
                how: How::No,
                why: "Cloudflare answers with a redirect, which is not followed with a token."
                    .into(),
            });
        }
        let value: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
        if (200..300).contains(&status) && value["success"] == true {
            return Ok(value["result"].clone());
        }
        let code = value["errors"][0]["code"].as_u64().unwrap_or_default();
        let message = value["errors"][0]["message"].as_str().unwrap_or_default();
        // 6003 and 6111: the header with the token is not understood.
        if matches!(status, 401 | 403) || matches!(code, 6003 | 6111 | 9109 | 10000) {
            return Err(Refused {
                how: How::Token,
                why: self.hide(&format!(
                    "Cloudflare refuses the token ({message}). It needs Zone:Read and DNS:Edit \
                     for the zone."
                )),
            });
        }
        Err(Refused {
            // Something in front of it gave up, or the answer is not one of the API.
            how: if (502..=504).contains(&status) || value.is_null() {
                How::Lost
            } else {
                How::No
            },
            why: if message.is_empty() {
                format!("Cloudflare answers with status {status}.")
            } else {
                self.hide(&format!("Cloudflare says: {message}"))
            },
        })
    }

    fn list(&self, path: &str) -> Result<Vec<Value>> {
        match self.call("GET", path, None).map_err(|no| Error(no.why))? {
            Value::Array(all) => Ok(all),
            _ => Err(Error("Cloudflare gave no list.".into())),
        }
    }

    /// Takes the token out of a text that goes to the screen.
    fn hide(&self, text: &str) -> String {
        clean(&clean(text, usize::MAX).replace(&self.token, "***"), 500)
    }
}

/// An id, which goes into the path of a request.
fn id(v: &Value) -> Result<String> {
    v.as_str()
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(str::to_owned)
        .ok_or_else(|| Error("Cloudflare gave no usable id.".into()))
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn body(kind: &str, name: &str, content: &str) -> Value {
    json!({"type": kind, "name": name, "content": content})
}

fn new_record(name: &str, to: &Target, proxied: bool) -> Value {
    let mut new = body(to.kind(), name, &to.content());
    // 1 is "automatic".
    new["ttl"] = json!(1);
    new["proxied"] = json!(proxied);
    new["comment"] = json!(MARK);
    new
}

impl Provider for Cloudflare {
    fn zone(&self, name: &str) -> Result<Option<Zone>> {
        let all = self.list(&format!("zones?name={name}&per_page=50"))?;
        let found = all
            .iter()
            .filter(|z| text(&z["name"]) == name)
            .min_by_key(|z| z["status"] != "active");
        found
            .map(|z| {
                Ok(Zone {
                    id: id(&z["id"])?,
                    name: name.to_owned(),
                    active: z["status"] == "active",
                })
            })
            .transpose()
    }

    fn records(&self, zone: &Zone, name: &str) -> Result<Vec<Record>> {
        let asked = name.replace('*', "%2A");
        let path = format!(
            "zones/{}/dns_records?name.exact={asked}&per_page=100",
            zone.id
        );
        self.list(&path)?
            .iter()
            .filter(|r| text(&r["name"]).eq_ignore_ascii_case(name))
            .map(|r| {
                Ok(Record {
                    id: id(&r["id"])?,
                    kind: text(&r["type"]),
                    name: text(&r["name"]),
                    content: text(&r["content"]),
                    proxied: r["proxied"] == true,
                    ours: r["comment"] == MARK,
                })
            })
            .collect()
    }

    /// In one batch, which Cloudflare does as a whole: deletes first, then patches, then new
    /// ones. The type of a record cannot be changed, only replaced.
    fn write(&self, zone: &Zone, name: &str, ops: &[Op]) -> std::result::Result<(), Refused> {
        let (mut deletes, mut patches, mut posts) = (Vec::new(), Vec::new(), Vec::new());
        for op in ops {
            match op {
                Op::Create(to) => posts.push(new_record(name, to, false)),
                Op::Change(r, to, unproxy) => {
                    let mut new = match to {
                        Some(to) => body(to.kind(), &r.name, &to.content()),
                        None => body(&r.kind, &r.name, &r.content),
                    };
                    new["id"] = json!(r.id);
                    if *unproxy {
                        new["proxied"] = json!(false);
                    }
                    patches.push(new);
                }
                Op::Replace(r, to, proxied) => {
                    deletes.push(json!({"id": r.id}));
                    posts.push(new_record(name, to, *proxied));
                }
                Op::Delete(r) => deletes.push(json!({"id": r.id})),
            }
        }
        let all = json!({"deletes": deletes, "patches": patches, "posts": posts});
        let path = format!("zones/{}/dns_records/batch", zone.id);
        self.call("POST", &path, Some(&all)).map(drop)
    }
}
