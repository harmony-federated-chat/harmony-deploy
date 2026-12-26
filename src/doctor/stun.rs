// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What `doctor` says to a TURN server: a STUN binding request, and one allocation with the
//! credentials Harmony would give a client, which is given back at once.

use base64::Engine as _;
use md5::{Digest, Md5};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};

use super::sources::Channel;

const MAGIC: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const BINDING: u16 = 0x0001;
const ALLOCATE: u16 = 0x0003;
const REFRESH: u16 = 0x0004;
const SUCCESS: u16 = 0x0100;
const USERNAME: u16 = 0x0006;
const INTEGRITY: u16 = 0x0008;
const ERROR: u16 = 0x0009;
const LIFETIME: u16 = 0x000d;
const REALM: u16 = 0x0014;
const NONCE: u16 = 0x0015;
const TRANSPORT: u16 = 0x0019;

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// No answer, or not one of a STUN server.
    Silent(String),
    /// The server answered with this error code.
    Code(u16),
}

/// A user name that is good for an hour and its password, made from the shared secret.
pub fn credentials(secret: &str, now: u64) -> (String, String) {
    let user = format!("{}:doctor", now + 3600);
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret.as_bytes());
    let password = base64::engine::general_purpose::STANDARD
        .encode(hmac::sign(&key, user.as_bytes()).as_ref());
    (user, password)
}

/// A message. With a `key` it is signed.
fn message(kind: u16, id: [u8; 12], attributes: &[(u16, &[u8])], key: Option<&[u8]>) -> Vec<u8> {
    let mut m = kind.to_be_bytes().to_vec();
    m.extend([0, 0]);
    m.extend(MAGIC);
    m.extend(id);
    for (attribute, value) in attributes {
        m.extend(attribute.to_be_bytes());
        m.extend((value.len() as u16).to_be_bytes());
        m.extend(*value);
        m.resize(m.len().div_ceil(4) * 4, 0);
    }
    // The signature covers the length with itself in it.
    let length = m.len() - 20 + if key.is_some() { 24 } else { 0 };
    m[2..4].copy_from_slice(&(length as u16).to_be_bytes());
    if let Some(key) = key {
        let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
        let signature = hmac::sign(&key, &m);
        m.extend(INTEGRITY.to_be_bytes());
        m.extend([0, 20]);
        m.extend(signature.as_ref());
    }
    m
}

struct Answer {
    kind: u16,
    attributes: Vec<(u16, Vec<u8>)>,
}

impl Answer {
    fn get(&self, attribute: u16) -> Option<&[u8]> {
        self.attributes
            .iter()
            .find(|(a, _)| *a == attribute)
            .map(|(_, v)| v.as_slice())
    }

    fn code(&self) -> u16 {
        self.get(ERROR)
            .and_then(|v| Some(u16::from(*v.get(2)? & 7) * 100 + u16::from(*v.get(3)?)))
            .unwrap_or(0)
    }
}

fn ask(channel: &mut dyn Channel, message: &[u8]) -> Result<Answer, Refused> {
    let answer = channel.exchange(message).map_err(Refused::Silent)?;
    parse(&answer, &message[8..20]).ok_or_else(|| Refused::Silent("not a STUN answer".into()))
}

fn parse(data: &[u8], id: &[u8]) -> Option<Answer> {
    if data.len() < 20 || data[8..20] != *id {
        return None;
    }
    let kind = u16::from_be_bytes([data[0], data[1]]);
    let length = usize::from(u16::from_be_bytes([data[2], data[3]]));
    let mut rest = data.get(20..20 + length)?;
    let mut attributes = Vec::new();
    while rest.len() >= 4 {
        let attribute = u16::from_be_bytes([rest[0], rest[1]]);
        let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        attributes.push((attribute, rest.get(4..4 + length)?.to_vec()));
        rest = rest.get(4 + length.div_ceil(4) * 4..).unwrap_or_default();
    }
    Some(Answer { kind, attributes })
}

fn transaction() -> [u8; 12] {
    let mut id = [0; 12];
    // Only tells answers apart.
    let _ = SystemRandom::new().fill(&mut id);
    id
}

pub fn binding(channel: &mut dyn Channel) -> Result<(), Refused> {
    let answer = ask(channel, &message(BINDING, transaction(), &[], None))?;
    if answer.kind == BINDING | SUCCESS {
        Ok(())
    } else {
        Err(Refused::Code(answer.code()))
    }
}

/// Takes a relay, as a client behind a strict firewall does, and gives it back.
pub fn allocate(channel: &mut dyn Channel, user: &str, password: &str) -> Result<(), Refused> {
    let udp = [17, 0, 0, 0];
    let first = ask(
        channel,
        &message(ALLOCATE, transaction(), &[(TRANSPORT, &udp)], None),
    )?;
    let (Some(realm), Some(nonce)) = (first.get(REALM), first.get(NONCE)) else {
        return Err(Refused::Code(first.code()));
    };
    let (realm, nonce) = (realm.to_vec(), nonce.to_vec());
    let mut hash = Md5::new();
    hash.update(user.as_bytes());
    hash.update(b":");
    hash.update(&realm);
    hash.update(b":");
    hash.update(password.as_bytes());
    let key = hash.finalize();
    let signed = |kind, what: (u16, &[u8])| {
        let attributes = [
            what,
            (USERNAME, user.as_bytes()),
            (REALM, &realm[..]),
            (NONCE, &nonce[..]),
        ];
        message(kind, transaction(), &attributes, Some(&key))
    };
    let answer = ask(channel, &signed(ALLOCATE, (TRANSPORT, &udp)))?;
    if answer.kind != ALLOCATE | SUCCESS {
        return Err(Refused::Code(answer.code()));
    }
    // If this gets lost, the relay ends by itself.
    let _ = ask(channel, &signed(REFRESH, (LIFETIME, &[0; 4])));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The request with long-term credentials of RFC 5769, 2.4.
    #[test]
    fn signed_like_the_standard() {
        let user = "\u{30de}\u{30c8}\u{30ea}\u{30c3}\u{30af}\u{30b9}";
        let key = Md5::digest(format!("{user}:example.org:TheMatrIX"));
        let id = [
            0x78, 0xad, 0x34, 0x33, 0xc6, 0xad, 0x72, 0xc0, 0x29, 0xda, 0x41, 0x2e,
        ];
        let attributes: [(u16, &[u8]); 3] = [
            (USERNAME, user.as_bytes()),
            (NONCE, b"f//499k954d6OL34oL9FSTvy64sA"),
            (REALM, b"example.org"),
        ];
        let m = message(BINDING, id, &attributes, Some(&key));
        assert_eq!(
            m[m.len() - 20..],
            [
                0xf6, 0x70, 0x24, 0x65, 0x6d, 0xd6, 0x4a, 0x3e, 0x02, 0xb8, 0xe0, 0x71, 0x2e, 0x85,
                0xc9, 0xa2, 0x8c, 0xa8, 0x96, 0x66
            ]
        );
        assert_eq!(m.len(), 20 + 96);
    }
}
