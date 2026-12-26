// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the answers name and this machine does not have.

use std::path::Path;

use crate::answers::{Answers, Certificate};
use crate::render;

/// Compose must not make a folder for certificates, so it stops when there is none.
pub fn missing_certificate_folder(a: &Answers) -> Option<&Path> {
    let Certificate::Files { certificate, key } = a.certificate() else {
        return None;
    };
    [certificate, key]
        .into_iter()
        .map(|file| render::certificate_root(file))
        .find(|dir| a.has_turns() && matches!(dir.try_exists(), Ok(false)))
}

/// What this machine shows: files that are not there, an address it does not have.
pub fn warnings(a: &Answers) -> Vec<String> {
    let mut all = Vec::new();
    if let Some(folder) = missing_certificate_folder(a) {
        all.push(format!(
            "{} is not there. Until it is, the server does not start: get the certificate first.",
            folder.display()
        ));
    } else if let Certificate::Files { certificate, key } = a.certificate()
        && a.has_turns()
    {
        for file in [certificate, key] {
            if let Err(e) = std::fs::File::open(file) {
                all.push(if e.kind() == std::io::ErrorKind::PermissionDenied {
                    format!(
                        "You may not read {}. That is right for a key, and root's containers can. \
                         Podman without root cannot.",
                        file.display()
                    )
                } else {
                    format!(
                        "{} is not there. Until it is, there is no TURN over TLS.",
                        file.display()
                    )
                });
            }
        }
    }
    if let Some(ip) = a.proxy.listen
        && std::net::UdpSocket::bind((ip, 0)).is_err()
    {
        all.push(format!(
            "This machine does not have the address {ip}, so the server cannot start with it. If it \
             is a VPN's, start that first."
        ));
    }
    all
}
