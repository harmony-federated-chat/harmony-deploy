// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The DNS records the server needs, made at the DNS provider: what is there is read, compared
//! with what [`crate::plan`] asks for, and made or changed. Only records that carry our mark are
//! changed without a question of their own, and no other name is touched.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use crate::answers::Answers;
use crate::npm::clean;
use crate::proxy::Kind;
use crate::{Error, Result, apply, net, plan};

/// The file in the stack's folder with the token, when the owner wanted it kept.
pub const TOKEN_FILE: &str = "cloudflare-token";

/// A part of the DNS that the provider manages.
#[derive(Clone, Debug)]
pub struct Zone {
    pub id: String,
    pub name: String,
    pub active: bool,
}

/// A record that is there.
#[derive(Clone, Debug)]
pub struct Record {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub content: String,
    /// The provider answers in its place (Cloudflare's orange cloud).
    pub proxied: bool,
    /// It carries our mark.
    pub ours: bool,
}

/// Why something was not written.
#[derive(Debug)]
pub struct Refused {
    pub how: How,
    pub why: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// The provider said no to this one.
    No,
    /// It takes nothing from this token.
    Token,
    /// It is not known what happened.
    Lost,
}

/// Where the records are. New records carry our mark and are not proxied.
pub trait Provider {
    /// The zone with exactly this name.
    fn zone(&self, name: &str) -> Result<Option<Zone>>;
    /// The records of exactly this name, of every type.
    fn records(&self, zone: &Zone, name: &str) -> Result<Vec<Record>>;
    fn create(&self, zone: &Zone, name: &str, to: &Target) -> std::result::Result<(), Refused>;
    /// Changes where it leads and whether it is proxied; the rest stays.
    fn change(
        &self,
        zone: &Zone,
        record: &Record,
        to: Option<&Target>,
        unproxy: bool,
    ) -> std::result::Result<(), Refused>;
    fn delete(&self, zone: &Zone, record: &Record) -> std::result::Result<(), Refused>;
}

/// Where a name leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    V4(Ipv4Addr),
    V6(Ipv6Addr),
    Name(String),
}

impl Target {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        match text.parse() {
            Ok(IpAddr::V4(ip)) if !ip.is_loopback() && !ip.is_unspecified() => {
                return Ok(Self::V4(ip));
            }
            Ok(IpAddr::V6(ip)) if !ip.is_loopback() && !ip.is_unspecified() => {
                return Ok(Self::V6(ip));
            }
            Ok(_) => return Err(Error(format!("{text} leads nowhere from outside."))),
            Err(_) => {}
        }
        let name = text.strip_suffix('.').unwrap_or(text).to_ascii_lowercase();
        let label = |l: &str| {
            !l.is_empty()
                && l.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
        };
        if name.len() > 253 || !name.contains('.') || !name.split('.').all(label) {
            return Err(Error(format!(
                "{:?} is no IP address and no name such as proxy.example.org.",
                clean(text, 80)
            )));
        }
        Ok(Self::Name(name))
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::V4(_) => "A",
            Self::V6(_) => "AAAA",
            Self::Name(_) => "CNAME",
        }
    }

    pub fn content(&self) -> String {
        match self {
            Self::V4(ip) => ip.to_string(),
            Self::V6(ip) => ip.to_string(),
            Self::Name(name) => name.clone(),
        }
    }

    fn is(&self, r: &Record) -> bool {
        r.kind == self.kind()
            && match self {
                Self::V4(ip) => r.content.parse() == Ok(*ip),
                Self::V6(ip) => r.content.parse() == Ok(*ip),
                Self::Name(name) => r.content.trim_end_matches('.').eq_ignore_ascii_case(name),
            }
    }

    /// An address that not everybody can reach.
    fn is_private(&self) -> bool {
        match self {
            Self::V4(ip) => !net::is_public(*ip),
            Self::V6(ip) => net::is_private(IpAddr::V6(*ip)),
            Self::Name(_) => false,
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.kind(), self.content())
    }
}

/// One name of the server.
struct Want {
    name: String,
    /// `None`: it has its record from elsewhere, and only the proxy is looked at.
    to: Option<Target>,
    /// Voice goes over UDP, which Cloudflare's proxy does not carry.
    voice: bool,
    /// The domain itself, when the server is elsewhere: a website may be there.
    website: bool,
}

/// Which targets the settings give, and whether the web's has to be asked for.
pub struct Names {
    wants: Vec<(String, bool, bool)>,
    /// The voice address of the settings.
    voice: Option<Target>,
    /// A tunnel's web records are made by its provider.
    tunnel: bool,
    /// What the web names get when nothing else is said.
    pub default: Option<Target>,
}

impl Names {
    /// The names that `init` says to make.
    pub fn of(a: &Answers) -> Self {
        let voice = a
            .voice
            .public_ips
            .first()
            .filter(|_| a.has_voice())
            .and_then(|ip| Target::parse(ip).ok());
        let turn = a.has_coturn().then(|| a.turn_host());
        let tunnel = a.proxy.kind == Kind::Tunnel;
        let is_turn = |name: &str| turn.as_deref() == Some(name);
        let mut wants: Vec<_> = plan::dns(a)
            .into_iter()
            .map(|r| {
                let website = a.has_web_host() && r.name == a.domain;
                (r.name.clone(), is_turn(&r.name), website)
            })
            .filter(|(_, voice, _)| *voice || !tunnel)
            .collect();
        // The name of a dynamic DNS that is the TURN server's own: its record is there.
        if let Some(turn) = &turn
            && voice == Some(Target::Name(turn.clone()))
            && !wants.iter().any(|(name, ..)| name == turn)
        {
            wants.push((turn.clone(), true, false));
        }
        let default = match a.proxy.kind {
            Kind::Remote | Kind::Tunnel => None,
            _ => voice.clone(),
        };
        Self {
            wants,
            voice,
            tunnel,
            default,
        }
    }

    /// Whether the owner has to say where the web names lead.
    pub fn need_target(&self) -> bool {
        self.wants
            .iter()
            .any(|(name, voice, _)| !(*voice && self.voice.is_some()) && !self.has_its_record(name))
    }

    fn has_its_record(&self, name: &str) -> bool {
        self.voice == Some(Target::Name(name.to_owned()))
    }

    fn wants(&self, web: Option<&Target>) -> Vec<Want> {
        self.wants
            .iter()
            .filter_map(|(name, voice, website)| {
                let to = if *voice && self.voice.is_some() {
                    self.voice.clone()
                } else {
                    web.cloned()
                };
                // A name never leads to itself.
                let to = to.filter(|to| *to != Target::Name(name.clone()));
                if to.is_none() && !voice {
                    return None;
                }
                Some(Want {
                    name: name.clone(),
                    to,
                    voice: *voice,
                    website: *website,
                })
            })
            .collect()
    }
}

/// What has to be done with one record.
#[derive(Debug)]
enum Op {
    Create(Target),
    /// Where it leads, and whether the proxy goes off.
    Change(Record, Option<Target>, bool),
    Delete(Record),
}

impl Op {
    fn record(&self) -> Option<&Record> {
        match self {
            Self::Create(_) => None,
            Self::Change(r, ..) | Self::Delete(r) => Some(r),
        }
    }

    fn text(&self) -> String {
        let is = |r: &Record| {
            let proxied = if r.proxied { " (proxied)" } else { "" };
            format!("{} {}{proxied}", clean(&r.kind, 10), clean(&r.content, 80))
        };
        match self {
            Self::Create(to) => to.to_string(),
            Self::Change(r, Some(to), _) => format!("{} -> {to}", is(r)),
            Self::Change(r, None, _) => format!("{} -> DNS only", is(r)),
            Self::Delete(r) => format!("{} removed", is(r)),
        }
    }
}

#[derive(Debug)]
struct Item {
    name: String,
    zone: Zone,
    ops: Vec<Op>,
    /// Why nothing is done.
    keep: String,
    notes: Vec<String>,
    /// It is not as it should be, and we cannot help that.
    fault: Option<String>,
}

impl Item {
    /// It would change or delete a record that somebody else made.
    fn is_foreign(&self) -> bool {
        self.ops.iter().any(|o| o.record().is_some_and(|r| !r.ours))
    }

    fn what(&self) -> String {
        let all: Vec<_> = self.ops.iter().map(Op::text).collect();
        all.join(", ")
    }
}

/// What there is to do.
#[derive(Debug)]
pub struct Plan {
    items: Vec<Item>,
    /// The addresses that get public by this.
    public: Vec<String>,
    tunnel: bool,
}

/// The zone of the name: the longest one that the provider has for us.
fn zone_of(
    provider: &dyn Provider,
    known: &mut Vec<(String, Option<Zone>)>,
    name: &str,
) -> Result<Option<Zone>> {
    let mut at = name;
    while at.contains('.') {
        let found = if let Some((_, zone)) = known.iter().find(|(n, _)| n == at) {
            zone.clone()
        } else {
            let zone = provider.zone(at)?;
            known.push((at.to_owned(), zone.clone()));
            zone
        };
        if found.is_some() {
            return Ok(found);
        }
        at = at.split_once('.').map_or("", |(_, rest)| rest);
    }
    Ok(None)
}

fn leads(r: &Record) -> bool {
    ["A", "AAAA", "CNAME"].contains(&&*r.kind)
}

/// The wildcard that answers `name` while it has no record of its own.
fn wildcard(provider: &dyn Provider, zone: &Zone, name: &str) -> Result<Vec<Record>> {
    let mut at = name;
    while let Some((_, rest)) = at.split_once('.') {
        if at == zone.name {
            break;
        }
        let records = provider.records(zone, &format!("*.{rest}"))?;
        if !records.is_empty() {
            return Ok(records);
        }
        at = rest;
    }
    Ok(Vec::new())
}

fn item(provider: &dyn Provider, zone: Zone, want: &Want) -> Result<Item> {
    let name = &want.name;
    let all = provider.records(&zone, name)?;
    let none_at_all = all.is_empty();
    let there: Vec<_> = all.into_iter().filter(leads).collect();
    let mut item = Item {
        name: name.clone(),
        zone,
        ops: Vec::new(),
        keep: String::new(),
        notes: Vec::new(),
        fault: None,
    };
    if !item.zone.active {
        item.notes.push(format!(
            "The zone {} is not active at the provider yet.",
            clean(&item.zone.name, 80)
        ));
    }
    let proxy_off = |r: &Record| want.voice && r.proxied;
    let udp = "It must be DNS only: Cloudflare's proxy carries no UDP, so voice does not work.";
    let Some(to) = &want.to else {
        if there.is_empty() {
            item.fault = Some("has no record yet; your dynamic DNS makes it.".into());
        }
        for r in there.into_iter().filter(|r| proxy_off(r)) {
            item.ops.push(Op::Change(r, None, true));
        }
        if item.ops.is_empty() {
            "as it should be".clone_into(&mut item.keep);
        } else {
            item.notes.push(udp.into());
        }
        return Ok(item);
    };
    if there.iter().any(proxy_off) {
        item.notes.push(udp.into());
    }
    if let Some(at) = there.iter().position(|r| to.is(r)) {
        let mut there = there;
        let right = there.remove(at);
        if proxy_off(&right) {
            item.ops.push(Op::Change(right, None, true));
        } else if right.proxied {
            "as it should be, behind Cloudflare's proxy, which stays".clone_into(&mut item.keep);
        } else {
            "as it should be".clone_into(&mut item.keep);
        }
        item.ops.extend(there.into_iter().map(Op::Delete));
        return Ok(item);
    }
    if want.website && !there.is_empty() && !there.iter().any(|r| r.ours) {
        "left alone: your website may be there. It must pass /.well-known/polyproto-core on to \
         Harmony"
            .clone_into(&mut item.keep);
        return Ok(item);
    }
    if none_at_all {
        let over = wildcard(provider, &item.zone, name)?;
        let over: Vec<_> = over.into_iter().filter(leads).collect();
        if let Some(first) = over.first() {
            let by = clean(&first.name, 80);
            if over.len() == 1 && to.is(first) && !proxy_off(first) && !want.website {
                item.keep = format!("as it should be: {by} covers it");
                return Ok(item);
            }
            item.notes.push(format!(
                "until now answered by {by}: {} {}",
                clean(&first.kind, 10),
                clean(&first.content, 80)
            ));
        }
    }
    let mut there = there;
    // The one that is changed: of the same type rather than another, and ours rather than not.
    let best = (0..there.len()).max_by_key(|&i| (there[i].kind == to.kind(), there[i].ours));
    match best {
        None => item.ops.push(Op::Create(to.clone())),
        Some(at) => {
            let old = there.remove(at);
            let unproxy = proxy_off(&old);
            // What conflicts with it goes first.
            item.ops.extend(there.into_iter().map(Op::Delete));
            item.ops.push(Op::Change(old, Some(to.clone()), unproxy));
        }
    }
    Ok(item)
}

/// Reads what is there. Writes nothing.
pub fn read(provider: &dyn Provider, names: &Names, web: Option<&Target>) -> Result<Plan> {
    let mut known = Vec::new();
    let mut wants = names.wants(web);
    let mut items = Vec::new();
    let mut n = 0;
    while n < wants.len() {
        let want = &wants[n];
        let Some(zone) = zone_of(provider, &mut known, &want.name)? else {
            // What is only looked at may be at another provider.
            if want.to.is_none() {
                n += 1;
                continue;
            }
            return Err(Error(format!(
                "Cloudflare shows the token no zone for {}. It needs Zone:Read and DNS:Edit for \
                 that zone.",
                want.name
            )));
        };
        items.push(item(provider, zone, want)?);
        // Voice that leads to another name is proxied when that one is.
        if want.voice
            && let Some(Target::Name(to)) = &want.to
            && !wants.iter().any(|w| w.name == *to)
        {
            let to = to.clone();
            wants.push(Want {
                name: to,
                to: None,
                voice: true,
                website: false,
            });
        }
        n += 1;
    }
    let mut public: Vec<_> = wants
        .iter()
        .filter_map(|w| w.to.as_ref())
        .filter(|t| !matches!(t, Target::Name(_)))
        .map(Target::content)
        .collect();
    public.sort();
    public.dedup();
    for (item, want) in items.iter_mut().filter_map(|i| {
        let want = wants.iter().find(|w| w.name == i.name)?;
        Some((i, want))
    }) {
        if let Some(to) = want.to.as_ref().filter(|t| t.is_private())
            && !item.ops.is_empty()
        {
            item.notes.push(format!(
                "{} is not a public address: only your own network reaches it.",
                to.content()
            ));
        }
    }
    Ok(Plan {
        items,
        public,
        tunnel: names.tunnel,
    })
}

impl Plan {
    pub fn has_changes(&self) -> bool {
        self.items.iter().any(|i| !i.ops.is_empty())
    }

    /// Names whose records somebody else made, with what would happen to them.
    pub fn foreign(&self) -> Vec<(String, String)> {
        self.items
            .iter()
            .filter(|i| i.is_foreign())
            .map(|i| (i.name.clone(), i.what()))
            .collect()
    }

    /// Whether something is to be written that needs no question of its own.
    pub fn has_own_changes(&self) -> bool {
        self.items
            .iter()
            .any(|i| !i.ops.is_empty() && !i.is_foreign())
    }

    /// One line per name.
    pub fn text(&self) -> String {
        let width = self.items.iter().map(|i| i.name.len()).max();
        let width = width.unwrap_or_default();
        let mut s = String::new();
        if self.tunnel {
            s += "The web names are made by your tunnel's provider, and are not touched here.\n";
        }
        for i in &self.items {
            let what = if i.ops.is_empty() {
                if i.keep.is_empty() {
                    i.fault.clone().unwrap_or_default()
                } else {
                    i.keep.clone()
                }
            } else if i.is_foreign() {
                format!("not made by harmony-deploy: {}", i.what())
            } else if matches!(i.ops[..], [Op::Create(_)]) {
                format!("new      {}", i.what())
            } else {
                format!("changed  {}", i.what())
            };
            let _ = writeln!(s, "  {:width$}  {what}", i.name);
            for note in &i.notes {
                let _ = writeln!(s, "      {note}");
            }
        }
        if self.has_changes() && !self.public.is_empty() {
            let _ = writeln!(
                s,
                "DNS records are public: anybody can look up {}.",
                self.public.join(" and ")
            );
        }
        s
    }

    /// What is not as it should be, a line each, but for the names in `declined`.
    pub fn left(&self, declined: &[String]) -> String {
        let mut s = String::new();
        for i in &self.items {
            if declined.contains(&i.name) {
                let _ = writeln!(s, "{}: left as it was.", i.name);
            } else if !i.ops.is_empty() {
                let _ = writeln!(s, "{}: not as it should be: {}", i.name, i.what());
            } else if let Some(fault) = &i.fault {
                let _ = writeln!(s, "{}: {fault}", i.name);
            }
        }
        s
    }
}

/// Writes what `plan` says, but for the names in `declined`. `stop` is asked between two
/// writes. Returns what went wrong.
pub fn apply(
    provider: &dyn Provider,
    plan: &Plan,
    declined: &[String],
    stop: &dyn Fn() -> bool,
) -> String {
    let mut wrong = String::new();
    for i in plan.items.iter().filter(|i| !declined.contains(&i.name)) {
        for op in &i.ops {
            if stop() {
                return wrong + "Stopped. Run this again to do the rest.\n";
            }
            let done = match op {
                Op::Create(to) => provider.create(&i.zone, &i.name, to),
                Op::Change(r, to, unproxy) => provider.change(&i.zone, r, to.as_ref(), *unproxy),
                Op::Delete(r) => provider.delete(&i.zone, r),
            };
            if let Err(no) = done {
                let _ = writeln!(wrong, "{}: {} failed. {}", i.name, op.text(), no.why);
                match no.how {
                    How::No => break,
                    How::Token => return wrong,
                    // It is not known what was done, so nothing more is.
                    How::Lost => return wrong + "Run this again to see what was done.\n",
                }
            }
        }
    }
    wrong
}

/// Keeps the token in the folder, for its owner alone.
pub fn keep_token(dir: &Path, token: &str) -> Result<()> {
    let folder = std::fs::metadata(dir)
        .map_err(|e| Error(format!("Could not open {}: {e}", dir.display())))?;
    let owner = apply::owner_of(&folder);
    apply::write(&dir.join(TOKEN_FILE), &format!("{token}\n"), 0o600, owner)
}
