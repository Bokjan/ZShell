//! Importing hosts from an OpenSSH client config (`~/.ssh/config`) as session profiles.
//!
//! Import is a one-time copy: each concrete `Host` alias (no wildcards) becomes a profile
//! with the settings `ssh` would use for it, including those inherited from `Host *`.
//! `ProxyJump` hosts are imported too, as profiles of their own, and each `ProxyCommand` as a
//! command proxy (one per distinct command).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::Serialize;
use ssh2_config::{ForwardAgent, ForwardDestination, ForwardListen, HostParams, ParseRule, SshConfig};
use ts_rs::TS;

use crate::error::{Error, Result};
use crate::model::{local_username, AuthMethod, Connection, EnvVar, Profile, Remote, SshOptions};
use crate::model::{ForwardKind, ForwardRule, ALL_ADDRESSES};
use crate::model::{Proxy, ProxyKind};

mod sanitize;
use sanitize::{sanitize, Invalid};

/// A host found in the config, as it would be imported.
#[derive(Debug, Serialize, TS)]
#[ts(rename = "ImportCandidate")]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    /// `ProxyJump` entries as written: aliases or `[user@]host[:port]`. Also the host of a
    /// `ProxyCommand ssh -W %h:%p host`, the older way to write it.
    pub jump_hosts: Vec<String>,
    /// Any other `ProxyCommand`, as written.
    pub proxy_command: Option<String>,
    pub keepalive_interval: u32,
    pub forwards: Vec<ForwardRule>,
    pub forward_agent: bool,
    /// From `SetEnv`.
    pub env: Vec<EnvVar>,
    /// The name of an existing profile for the same alias or address; such hosts are not
    /// imported again.
    pub existing: Option<String>,
    /// That profile's id: the name may also be another session's (a Telnet one).
    #[serde(skip)]
    #[ts(skip)]
    pub existing_id: Option<String>,
    /// Options in the config that are not imported.
    pub skipped: Vec<String>,
}

pub fn default_path() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".ssh").join("config"))
}

/// The hosts a config would import, and a digest of it with the files it includes: importing
/// them is refused once either has changed.
#[derive(Debug, Serialize, TS)]
#[ts(rename = "SshConfigScan")]
pub struct Scan {
    pub candidates: Vec<Candidate>,
    pub digest: String,
}

pub fn scan(path: &Path, existing: &[Profile]) -> Result<Scan> {
    let Opened { config, has_match, invalid, digest } = open(path, None)?;
    let mut candidates: Vec<Candidate> = aliases(&config).into_iter().map(|alias| candidate(&config, alias, existing)).collect();
    for candidate in &mut candidates {
        for group in &invalid {
            if group.block.as_deref().is_none_or(|block| host_line_matches(block, &candidate.alias)) {
                group.keywords.iter().for_each(|keyword| skip(&mut candidate.skipped, keyword));
            }
        }
        // A `Match` block may apply to any host.
        if has_match {
            skip(&mut candidate.skipped, "Match");
        }
    }
    Ok(Scan { candidates, digest })
}

/// A config to import from, read and parsed (see [`open`]).
pub struct Opened {
    config: SshConfig,
    /// Whether it has `Match` blocks, which are not imported.
    has_match: bool,
    /// Options left out because ssh2-config can't read their value, by block (see [`sanitize`]).
    invalid: Vec<Invalid>,
    /// Of the text read, the files it includes inlined (SHA-256, in hex).
    digest: String,
}

/// Reads and parses the config at `path`. `digest` is the one [`scan`] gave: a config that
/// has changed since, or a file it includes, isn't imported (`import.fileChanged`), since what
/// it would add (proxy commands, forwarding rules) isn't what was shown. Done before the
/// sessions are changed, which wait meanwhile: an `Include` may be on a slow disk.
pub fn open(path: &Path, digest: Option<&str>) -> Result<Opened> {
    use sha2::Digest;

    let mut text = String::new();
    let has_match = preprocess_with(path, &user_dir(), 0, false, &mut text)?;
    let read: String = sha2::Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    if digest.is_some_and(|digest| digest != read) {
        return Err(Error::new("import.fileChanged").param("path", path.display()));
    }
    // The digest is of the text as read: sanitizing it gives the same text each time.
    let (text, invalid) = sanitize(&text);
    let config = SshConfig::default()
        .parse(&mut text.as_bytes(), ParseRule::ALLOW_UNKNOWN_FIELDS)
        .map_err(|e| Error::new("import.parseFailed").param("path", path.display()).detail(e))?;
    Ok(Opened { config, has_match, invalid, digest: read })
}

/// The proxies and profiles to add for importing `selected` from the config (see [`open`]),
/// with ids assigned and jump hosts and proxies resolved. Jump hosts not yet in `existing`,
/// and proxy commands not yet in `proxies`, are added as well.
pub fn plan(opened: &Opened, selected: &[String], existing: &[Profile], proxies: &[Proxy]) -> Result<(Vec<Proxy>, Vec<Profile>)> {
    let config = &opened.config;
    let known: HashSet<String> = aliases(config).into_iter().collect();

    // Profile id for every alias involved, following ProxyJump chains.
    let mut ids: HashMap<String, String> = HashMap::new();
    let mut pending = Vec::new();
    let mut queue: VecDeque<String> = selected.iter().cloned().collect();
    while let Some(alias) = queue.pop_front() {
        if ids.contains_key(&alias) || !known.contains(&alias) {
            continue;
        }
        let mut candidate = candidate(config, alias.clone(), existing);
        if let Some(id) = candidate.existing_id {
            ids.insert(alias, id);
            continue;
        }
        candidate.jump_hosts = jump_chain(config, &candidate.jump_hosts, &known, existing, 0);
        queue.extend(candidate.jump_hosts.iter().filter(|jump| known.contains(*jump)).cloned());
        ids.insert(alias, new_id());
        pending.push(candidate);
    }

    let mut profiles = Vec::new();
    let mut new_proxies: Vec<Proxy> = Vec::new();
    // Jump hosts written as addresses, by address, to share one profile between hosts.
    let mut by_address: HashMap<(String, u16, String), String> = HashMap::new();
    for candidate in pending {
        let mut jump_hosts = Vec::new();
        for jump in &candidate.jump_hosts {
            if let Some(id) = ids.get(jump) {
                jump_hosts.push(id.clone());
                continue;
            }
            // An alias with another user or port (`admin@bastion`, `bastion:2222`) still has the
            // alias's address and key, as in `ssh`.
            let (user, host, port) = split_destination(jump);
            let alias = known.contains(&host).then(|| self::candidate(config, host.clone(), existing));
            let (host, port, username) = match &alias {
                Some(alias) => (alias.host.clone(), port.unwrap_or(alias.port), user.unwrap_or_else(|| alias.username.clone())),
                None => (host, port.unwrap_or(22), user.unwrap_or_else(local_username)),
            };
            let key = (host.clone(), port, username.clone());
            let found = existing
                .iter()
                .find(|p| p.ssh().is_some_and(|ssh| (&ssh.remote.host, ssh.remote.port, &ssh.remote.username) == (&key.0, key.1, &key.2)));
            let id = match (found, by_address.get(&key)) {
                (Some(profile), _) => profile.id.clone(),
                (None, Some(id)) => id.clone(),
                (None, None) => {
                    let id = new_id();
                    by_address.insert(key, id.clone());
                    let mut ssh = SshOptions::new(Remote::new(host, port, username));
                    if let Some(alias) = alias {
                        ssh.auth = alias.auth;
                        ssh.remote.keepalive_interval = alias.keepalive_interval;
                    }
                    profiles.push(new_profile(id.clone(), jump.clone(), ssh));
                    id
                }
            };
            jump_hosts.push(id);
        }
        let remote = Remote {
            jump_hosts,
            keepalive_interval: candidate.keepalive_interval,
            ..Remote::new(candidate.host, candidate.port, candidate.username)
        };
        let mut ssh =
            SshOptions { auth: candidate.auth, forward_agent: candidate.forward_agent, env: candidate.env, ..SshOptions::new(remote) };
        if let Some(command) = candidate.proxy_command {
            let same = |p: &&Proxy| p.kind == ProxyKind::Command && p.command == command;
            ssh.remote.proxy = Some(match proxies.iter().chain(&new_proxies).find(same) {
                Some(proxy) => proxy.id.clone(),
                None => {
                    let proxy = Proxy {
                        id: new_id(),
                        name: command.clone(),
                        kind: ProxyKind::Command,
                        host: String::new(),
                        port: 0,
                        username: String::new(),
                        command,
                    };
                    new_proxies.push(proxy.clone());
                    proxy.id
                }
            });
        }
        // Normalizing fills in the default bind address, as saving from the panel does.
        ssh.forwards = candidate.forwards.into_iter().filter_map(|rule| ForwardRule { id: new_id(), ..rule }.normalize().ok()).collect();
        profiles.push(new_profile(ids[&candidate.alias].clone(), candidate.alias, ssh));
    }
    // Checked and tidied as saving does, as an import from a sessions file is.
    for proxy in &mut new_proxies {
        proxy.normalize().map_err(|e| Error::new("import.invalidProxy").param("name", &proxy.name).detail(e))?;
    }
    for profile in &mut profiles {
        profile.normalize_imported().map_err(|e| Error::new("import.invalidSession").param("name", &profile.name).detail(e))?;
    }
    Ok((new_proxies, profiles))
}

/// How deeply `Include`s may nest, as in OpenSSH, which also stops with an error (a file that
/// includes itself).
const MAX_INCLUDE_DEPTH: usize = 16;
/// Stands in for a `Match` line: a block that applies to no host and is not one to import.
const SKIPPED_MATCH: &str = "Host *.zshell-skipped-match.invalid";

/// Appends the config at `path` to `out` as ssh2-config is to read it, and returns whether it
/// has a `Match` block. Import doesn't decide `Match` criteria (ssh2-config would need a hook
/// to run `exec` and others, and `host` or `user` would be decided for the host being
/// imported rather than the session it becomes), so each `Match` line becomes a `Host` line
/// matching nothing and the hosts report `Match` as not imported. `Include`d files are
/// inlined here, as OpenSSH reads them, rather than left to ssh2-config: their text goes into
/// the digest, they nest no deeper than OpenSSH allows, network paths can be refused, and
/// [`option_in`] reads them too. Relative `Include`s are in `dir`: `~/.ssh` for the user's
/// config, `/etc/ssh` for the system's.
fn preprocess(path: &Path, dir: &Path, depth: usize, out: &mut String) -> Result<bool> {
    preprocess_with(path, dir, depth, true, out)
}

/// [`preprocess`], following `Include`s to network paths only if `network`: reading a file on
/// another computer's share signs in there as the user (Windows sends the account's NTLM
/// response), which a config chosen to import, perhaps someone else's, must not do as soon as
/// it is shown.
fn preprocess_with(path: &Path, dir: &Path, depth: usize, network: bool, out: &mut String) -> Result<bool> {
    let read_failed = |e: std::io::Error| Error::new("import.readFailed").param("path", path.display()).detail(e);
    let text = std::fs::read_to_string(path).map_err(read_failed)?;
    let mut has_match = false;
    // The block the lines are in: options after an `Include` inside it still belong to it,
    // even if the included file starts blocks of its own (as in OpenSSH).
    let mut block = None;
    for line in text.lines() {
        let key = keyword(line);
        if key.eq_ignore_ascii_case("match") {
            has_match = true;
            out.push_str(SKIPPED_MATCH);
            block = Some(SKIPPED_MATCH);
        } else if key.eq_ignore_ascii_case("include") {
            if depth >= MAX_INCLUDE_DEPTH {
                return Err(Error::new("import.includeTooDeep").param("path", path.display()));
            }
            let start = out.len();
            for pattern in arguments(line) {
                if !network && crate::model::is_network_path(pattern) {
                    return Err(Error::new("import.networkInclude").param("path", path.display()).param("include", pattern));
                }
                for included in include_paths(pattern, dir) {
                    has_match |= preprocess_with(&included, dir, depth + 1, network, out)?;
                }
            }
            let starts_blocks = out[start..].lines().any(|line| keyword(line).eq_ignore_ascii_case("host"));
            if starts_blocks {
                // Before any block, options apply to every host.
                out.push_str(block.unwrap_or("Host *"));
            }
        } else {
            if key.eq_ignore_ascii_case("host") {
                block = Some(line);
            }
            out.push_str(line);
        }
        out.push('\n');
    }
    Ok(has_match)
}

/// The keyword a config line starts with.
fn keyword(line: &str) -> &str {
    line.trim_start().split(|c: char| c.is_whitespace() || c == '=').next().unwrap_or_default()
}

/// The arguments after a config line's keyword, without quotes, up to a `#` comment.
fn arguments(line: &str) -> impl Iterator<Item = &str> {
    let trimmed = line.trim_start();
    let rest = trimmed[keyword(line).len()..].trim_start_matches(|c: char| c.is_whitespace() || c == '=');
    rest.split_whitespace().take_while(|arg| !arg.starts_with('#')).map(|arg| arg.trim_matches('"'))
}

/// The user's folder of OpenSSH files, where relative `Include`s of their config are.
fn user_dir() -> PathBuf {
    std::env::home_dir().unwrap_or_default().join(".ssh")
}

/// The value of option `name` for `host`, as OpenSSH reads it: the first given in a `Host`
/// block that applies to the host (or before any block), in the user's config, then the
/// system's (`/etc/ssh/ssh_config`, `%ProgramData%\ssh\ssh_config`). `Match` blocks, which
/// need more than the host to decide, are taken to apply to none. `None` if no readable file
/// gives one.
pub fn option_for_host(name: &str, host: &str) -> Option<String> {
    #[cfg(unix)]
    let system = Some(PathBuf::from("/etc/ssh"));
    #[cfg(windows)]
    let system = std::env::var_os("PROGRAMDATA").map(|dir| PathBuf::from(dir).join("ssh"));
    let user = std::env::home_dir().map(|_| (user_dir().join("config"), user_dir()));
    let files = user.into_iter().chain(system.map(|dir| (dir.join("ssh_config"), dir)));
    files.into_iter().find_map(|(path, dir)| {
        let mut text = String::new();
        preprocess(&path, &dir, 0, &mut text).ok()?;
        option_in(&text, name, host)
    })
}

/// The value of option `name` for `host` in a config read by [`preprocess`].
fn option_in(text: &str, name: &str, host: &str) -> Option<String> {
    let mut applies = true;
    for line in text.lines() {
        let key = keyword(line);
        if key.eq_ignore_ascii_case("host") {
            applies = host_line_matches(line, host);
        } else if applies && key.eq_ignore_ascii_case(name) {
            return arguments(line).next().map(str::to_owned);
        }
    }
    None
}

/// Whether the block a `Host` line starts applies to `host`: one of its patterns matches it
/// and no negated one does, whatever else matches.
fn host_line_matches(line: &str, host: &str) -> bool {
    let (mut matched, mut negated) = (false, false);
    for pattern in arguments(line) {
        match pattern.strip_prefix('!') {
            Some(pattern) => negated |= glob_matches(pattern, host),
            None => matched |= glob_matches(pattern, host),
        }
    }
    matched && !negated
}

/// Whether `pattern` (with `*` and `?`) matches all of `host`, ignoring case.
fn glob_matches(pattern: &str, host: &str) -> bool {
    crate::ssh::known_hosts::glob_matches(pattern.as_bytes(), host.as_bytes())
}

/// The files an `Include` pattern names: relative to `dir` unless absolute, with `~`
/// expanded and wildcards matched (no match is no file, as in OpenSSH). As with OpenSSH's
/// glob(3), a wildcard doesn't match a leading dot (`.DS_Store`, an editor's swap file);
/// folders are left out too.
fn include_paths(pattern: &str, dir: &Path) -> Vec<PathBuf> {
    let home = std::env::home_dir().unwrap_or_default();
    let path = match pattern.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if Path::new(pattern).is_absolute() => PathBuf::from(pattern),
        None => dir.join(pattern),
    };
    let options = glob::MatchOptions { require_literal_leading_dot: true, ..glob::MatchOptions::new() };
    let mut paths: Vec<PathBuf> = glob::glob_with(&path.to_string_lossy(), options)
        .map(|paths| paths.flatten().filter(|path| !path.is_dir()).collect())
        .unwrap_or_default();
    paths.sort();
    paths
}

/// Concrete host aliases in file order: patterns without wildcards or negation.
fn aliases(config: &SshConfig) -> Vec<String> {
    let mut seen = HashSet::new();
    config
        .get_hosts()
        .iter()
        .flat_map(|host| &host.pattern)
        .filter(|clause| !clause.negated && !clause.pattern.contains(['*', '?']))
        .filter(|clause| seen.insert(clause.pattern.clone()))
        .map(|clause| clause.pattern.clone())
        .collect()
}

/// `path` with the home folder written as `~/`, as key paths are stored, so that the session
/// still works under another user name or on another computer. ssh2-config expands the `~`
/// of `IdentityFile ~/.ssh/key`.
fn home_relative(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if !rest.as_os_str().is_empty() => format!("~/{}", rest.to_string_lossy().replace('\\', "/")),
        _ => path.display().to_string(),
    }
}

fn candidate(config: &SshConfig, alias: String, existing: &[Profile]) -> Candidate {
    let params = config.query(&alias);
    let host = params.host_name.as_deref().map(|name| expand_host_tokens(name, &alias)).unwrap_or_else(|| alias.clone());
    let port = params.port.unwrap_or(22);
    let username = params.user.clone().unwrap_or_else(local_username);
    let identity_files = params.identity_file.clone().unwrap_or_default();
    let auth = match identity_files.first() {
        Some(path) => AuthMethod::PublicKey { key_path: home_relative(path, std::env::home_dir().as_deref()) },
        None => AuthMethod::Auto,
    };
    let mut jump_hosts: Vec<String> =
        params.proxy_jump.clone().unwrap_or_default().into_iter().filter(|jump| !jump.eq_ignore_ascii_case("none")).collect();
    let keepalive_interval = params.server_alive_interval.map_or(30, |interval| interval.as_secs().try_into().unwrap_or(u32::MAX));

    let mut skipped = Vec::new();
    let forwards = forwards(&params, &mut skipped);
    if identity_files.len() > 1 {
        skip(&mut skipped, "IdentityFile");
    }
    if params.certificate_file.is_some() {
        skip(&mut skipped, "CertificateFile");
    }
    // OpenSSH uses whichever of ProxyJump and ProxyCommand comes first; the parser doesn't
    // keep the order, so ProxyJump wins.
    let command = params.proxy_command.as_deref().map(without_comment).filter(|command| !command.is_empty());
    let proxy_command = match command.filter(|command| !command.eq_ignore_ascii_case("none")).map(str::to_owned) {
        Some(_) if !jump_hosts.is_empty() => {
            skip(&mut skipped, "ProxyCommand");
            None
        }
        Some(command) => match stdio_forward_host(&command) {
            Some(jump) => {
                jump_hosts.push(jump);
                None
            }
            None => Some(command),
        },
        None => None,
    };
    // Forwarding another agent than the one ZShell uses (a socket path) is not imported.
    let forward_agent = match &params.forward_agent {
        Some(ForwardAgent::Yes) => true,
        Some(ForwardAgent::Socket(socket)) if matches!(socket.as_str(), "$SSH_AUTH_SOCK" | "${SSH_AUTH_SOCK}") => true,
        None | Some(ForwardAgent::No) => false,
        Some(_) => {
            skip(&mut skipped, "ForwardAgent");
            false
        }
    };
    let env = params.set_env.as_ref().map(|set_env| env_vars(&set_env.0, &mut skipped)).unwrap_or_default();
    if !params.send_env.is_empty() {
        skip(&mut skipped, "SendEnv");
    }
    // Options that change how `ssh` connects but are not imported. `none` is the same as not
    // setting the commands and the provider; `IdentityAgent none` (no agent) and a
    // `HostKeyAlias` of any name still change it.
    let set = |value: &Option<String>| value.as_deref().is_some_and(|value| !value.eq_ignore_ascii_case("none"));
    let notable = [
        ("ForwardX11", params.forward_x11 == Some(true)),
        ("RemoteCommand", set(&params.remote_command)),
        ("LocalCommand", set(&params.local_command)),
        ("HostKeyAlias", params.host_key_alias.is_some()),
        ("IdentityAgent", params.identity_agent.is_some()),
        ("PKCS11Provider", set(&params.pkcs11_provider)),
    ];
    for (name, _) in notable.into_iter().filter(|(_, notable)| *notable) {
        skip(&mut skipped, name);
    }

    // Only SSH sessions: a Telnet session with the same name must not become a jump host.
    let existing = existing
        .iter()
        .filter_map(|p| Some((p, &p.ssh()?.remote)))
        .find(|(p, remote)| p.name == alias || (remote.host == host && remote.port == port && remote.username == username))
        .map(|(p, _)| p);
    let (existing, existing_id) = (existing.map(|p| p.name.clone()), existing.map(|p| p.id.clone()));
    Candidate {
        alias,
        host,
        port,
        username,
        auth,
        jump_hosts,
        proxy_command,
        keepalive_interval,
        forwards,
        forward_agent,
        env,
        existing,
        existing_id,
        skipped,
    }
}

/// Adds `name` to the options reported as not imported, if it isn't there yet.
fn skip(skipped: &mut Vec<String>, name: &str) {
    if !skipped.iter().any(|skipped| skipped.eq_ignore_ascii_case(name)) {
        skipped.push(name.to_owned());
    }
}

/// The variables of `SetEnv` (unquoted by the parser, the first of a name kept). Names a
/// session can't have (empty, or with a space, `=` or NUL) are reported as skipped.
fn env_vars(vars: &[(String, String)], skipped: &mut Vec<String>) -> Vec<EnvVar> {
    let valid = |name: &str| !name.is_empty() && !name.contains(['=', '\0']) && !name.chars().any(char::is_whitespace);
    let mut env = Vec::new();
    for (name, value) in vars {
        if valid(name) {
            env.push(EnvVar { name: name.clone(), value: value.clone() });
        } else {
            skip(skipped, "SetEnv");
        }
    }
    env
}

/// Forwarding rules from `LocalForward`, `RemoteForward` and `DynamicForward`, those of every
/// block that applies (`Host *` too), as in `ssh`; none with `ClearAllForwardings yes`. A rule
/// given in more than one block (or once with the default address and once without) is
/// imported once. Rules with a Unix socket at either end, also `host/port` (which OpenSSH
/// reads as a socket path), and remote SOCKS forwards (no target) are reported as skipped.
fn forwards(params: &HostParams, skipped: &mut Vec<String>) -> Vec<ForwardRule> {
    if params.clear_all_forwardings == Some(true) {
        return Vec::new();
    }
    let mut rules: Vec<ForwardRule> = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |kind, name, listen: Option<(String, u16)>, target: Option<(String, u16)>| match listen.zip(target) {
        Some(((bind_host, bind_port), (target_host, target_port))) => {
            let rule = ForwardRule {
                id: String::new(),
                kind,
                bind_host,
                bind_port,
                target_host,
                target_port,
                description: String::new(),
                auto_start: false,
            };
            if seen.insert(forward_key(&rule)) {
                rules.push(rule);
            }
        }
        None => skip(skipped, name),
    };
    for forward in &params.local_forward {
        add(ForwardKind::Local, "LocalForward", listen(&forward.listen), destination(&forward.destination));
    }
    for forward in &params.remote_forward {
        add(ForwardKind::Remote, "RemoteForward", listen(&forward.listen), forward.destination.as_ref().and_then(destination));
    }
    for forward in &params.dynamic_forward {
        add(ForwardKind::Dynamic, "DynamicForward", listen(forward), Some((String::new(), 0)));
    }
    rules
}

/// What makes two forwarding rules the same: their kind, where they listen, with the default
/// address filled in as normalizing does (`8080` is `127.0.0.1:8080`), and where they connect.
fn forward_key(rule: &ForwardRule) -> (u8, String, u16, String, u16) {
    let rule = rule.clone().normalize().unwrap_or_else(|_| rule.clone());
    (rule.kind as u8, rule.bind_host, rule.bind_port, rule.target_host, rule.target_port)
}

/// Where a forward listens: an empty host for a port alone (the default address, filled in
/// when the rule is normalized); an empty host written before the port (`:8080`) means every
/// address, `*` as the rule keeps it. `None` for a Unix socket.
fn listen(listen: &ForwardListen) -> Option<(String, u16)> {
    match listen {
        ForwardListen::Port(port) => Some((String::new(), *port)),
        ForwardListen::Host { host, port } if host.is_empty() => Some((ALL_ADDRESSES.to_owned(), *port)),
        ForwardListen::Host { host, port } => Some((host.clone(), *port)),
        ForwardListen::UnixSocket(_) => None,
    }
}

/// Where a forward connects to; `None` for a Unix socket.
fn destination(destination: &ForwardDestination) -> Option<(String, u16)> {
    match destination {
        ForwardDestination::Host { host, port } => Some((host.clone(), *port)),
        ForwardDestination::UnixSocket(_) => None,
    }
}

/// `host:port` or `[v6]:port` (also `host/port`, for `ProxyJump` entries written that way). A
/// single colon separates a port: an IPv6 address without brackets, which has several, has
/// no port.
fn parse_host_port(text: &str) -> Option<(String, u16)> {
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => {
            let (host, port) = rest.split_once("]:")?;
            (host, port)
        }
        None => match text.split_once(':') {
            Some((host, port)) if !port.contains(':') => (host, port),
            _ => text.rsplit_once('/')?,
        },
    };
    Some((host.to_owned(), port.parse().ok()?))
}

/// `[user@]host[:port]`, as used by `ProxyJump`, with only what is written.
fn split_destination(text: &str) -> (Option<String>, String, Option<u16>) {
    let (user, address) = match text.rsplit_once('@') {
        Some((user, address)) => (Some(user.to_owned()), address),
        None => (None, text),
    };
    match parse_host_port(address) {
        Some((host, port)) => (user, host, Some(port)),
        None => (user, address.trim_start_matches('[').trim_end_matches(']').to_owned(), None),
    }
}

/// How deeply jump hosts' own `ProxyJump`s are followed (a loop in the config ends here).
const MAX_JUMP_DEPTH: usize = 8;

/// The jump hosts to list for a host with these `ProxyJump` entries. `ssh` reaches a jump
/// host that has a `ProxyJump` of its own through those first, but ZShell doesn't follow a
/// jump host's jump hosts, so they go before it in the list.
fn jump_chain(config: &SshConfig, jumps: &[String], known: &HashSet<String>, existing: &[Profile], depth: usize) -> Vec<String> {
    let mut chain: Vec<String> = Vec::new();
    for jump in jumps {
        let host = split_destination(jump).1;
        if depth < MAX_JUMP_DEPTH && known.contains(&host) {
            let own = candidate(config, host, existing).jump_hosts;
            chain.extend(jump_chain(config, &own, known, existing, depth + 1));
        }
        chain.push(jump.clone());
    }
    let mut seen = HashSet::new();
    chain.retain(|jump| seen.insert(jump.clone()));
    chain
}

/// The jump host of `ssh [-q] [-l user] [-p port] -W %h:%p host`, written as a ProxyJump
/// entry (`[user@]host[:port]`); `None` for other commands. Words may be quoted for the shell
/// (`-W "%h:%p"`), as the command is kept as written.
fn stdio_forward_host(command: &str) -> Option<String> {
    let mut words = command.split_whitespace().map(unquote);
    let program = words.next()?;
    if program != "ssh" && !program.ends_with("/ssh") {
        return None;
    }
    let (mut forward, mut host, mut user, mut port) = (false, None, None, None);
    while let Some(word) = words.next() {
        match word {
            "-W" => forward = matches!(words.next()?, "%h:%p" | "[%h]:%p"),
            "-q" => {}
            "-l" => user = Some(words.next()?),
            "-p" => port = Some(words.next()?.parse::<u16>().ok()?),
            word if word.starts_with('-') || host.is_some() => return None,
            word => host = Some(word),
        }
    }
    let host = host.filter(|_| forward)?;
    let (user, host) = match host.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (user, host),
    };
    let address = match port {
        Some(port) => crate::model::host_port(host, port),
        // An IPv6 address in brackets, as a ProxyJump entry writes it.
        None if host.contains(':') => format!("[{host}]"),
        None => host.to_owned(),
    };
    Some(match user {
        Some(user) => format!("{user}@{address}"),
        None => address,
    })
}

/// A shell command without its comment: from the first word that starts with `#` outside
/// quotes, as `sh` reads it. ssh2-config keeps the rest of a `ProxyCommand` line as written,
/// comment included, and on Windows the command is run without a shell.
fn without_comment(command: &str) -> &str {
    let (mut quote, mut escaped, mut word_start) = (None, false, true);
    for (i, c) in command.char_indices() {
        let literal = std::mem::take(&mut escaped);
        if !literal {
            match (quote, c) {
                (None, '#') if word_start => return command[..i].trim(),
                (None | Some('"'), '\\') => escaped = true,
                (None, '"' | '\'') => quote = Some(c),
                (Some(open), c) if c == open => quote = None,
                _ => {}
            }
        }
        word_start = !literal && quote.is_none() && c.is_whitespace();
    }
    command.trim()
}

/// A word of a shell command without the quotes around it.
fn unquote(word: &str) -> &str {
    ['"', '\''].iter().find_map(|quote| word.strip_prefix(*quote)?.strip_suffix(*quote)).unwrap_or(word)
}

/// `%h` (the alias) and `%%` in `HostName`.
fn expand_host_tokens(name: &str, alias: &str) -> String {
    name.replace("%%", "\0").replace("%h", alias).replace('\0', "%")
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn new_profile(id: String, name: String, ssh: SshOptions) -> Profile {
    Profile { id, ..Profile::new(name, Connection::Ssh(ssh)) }
}

#[cfg(test)]
mod tests;
