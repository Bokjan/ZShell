//! Leaving out the lines of a config whose values ssh2-config can't read (see [`sanitize`]).

use std::collections::{HashMap, HashSet};

use ssh2_config::{DefaultAlgorithms, ParseRule, SshConfig};

use super::{keyword, SKIPPED_MATCH};

/// The options of one block of a config left out because their values can't be read.
pub(super) struct Invalid {
    /// The `Host` line of the block. `None` before any block, which applies to every host, and
    /// in a `Match` block, which may apply to any (as `Match` itself is reported).
    pub block: Option<String>,
    /// The options' keywords, once each, spelled as in ssh_config(5) when common ones.
    pub keywords: Vec<String>,
}

/// `text` (from [`super::preprocess`]) with the lines whose value ssh2-config can't read commented
/// out, and the options of those lines. ssh2-config refuses a whole config for one such value
/// (`Port abc`, a keyword with no value, a value newer than the OpenSSH it follows) and says
/// neither which line nor which option; importing the rest is more useful, the option left
/// out taking its default. ssh2-config reads every value of an option even after the first
/// has been taken, and none depends on the lines around it once `Include`s are inlined and
/// `Match` lines replaced, so each line is read on its own to find them. `Host` lines are
/// kept: leaving one out would put its options in the block before, so a config with an
/// invalid one still isn't imported (`import.parseFailed`).
pub(super) fn sanitize(text: &str) -> (String, Vec<Invalid>) {
    let empty = SshConfig::default().default_algorithms(DefaultAlgorithms::empty());
    let readable = |line: &str| empty.clone().parse(&mut line.as_bytes(), ParseRule::ALLOW_UNKNOWN_FIELDS).is_ok();
    let mut out = String::with_capacity(text.len());
    let mut invalid: Vec<Invalid> = Vec::new();
    // Where in `invalid` each block is, and the keywords (lowercase) found in each.
    let mut blocks: HashMap<Option<&str>, usize> = HashMap::new();
    let mut seen: HashSet<(String, Option<&str>)> = HashSet::new();
    let mut block = None;
    for line in text.lines() {
        let key = keyword(line);
        if key.eq_ignore_ascii_case("host") {
            block = (line != SKIPPED_MATCH).then_some(line);
        } else if !line.trim().is_empty() && !line.trim_start().starts_with('#') && !readable(line) {
            let keyword = KEYWORDS.iter().find(|known| known.eq_ignore_ascii_case(key)).map_or(key, |known| known);
            if seen.insert((keyword.to_ascii_lowercase(), block)) {
                let index = *blocks.entry(block).or_insert_with(|| {
                    invalid.push(Invalid { block: block.map(str::to_owned), keywords: Vec::new() });
                    invalid.len() - 1
                });
                invalid[index].keywords.push(keyword.to_owned());
            }
            out.push('#');
        }
        out.push_str(line);
        out.push('\n');
    }
    (out, invalid)
}

/// Common options as ssh_config(5) spells them: an invalid one is reported spelled so,
/// whatever its case in the file. Others are reported as written.
const KEYWORDS: &[&str] = &[
    "AddKeysToAgent",
    "AddressFamily",
    "BatchMode",
    "CertificateFile",
    "Ciphers",
    "ClearAllForwardings",
    "Compression",
    "ConnectTimeout",
    "ControlMaster",
    "ControlPath",
    "ControlPersist",
    "DynamicForward",
    "ForwardAgent",
    "ForwardX11",
    "GatewayPorts",
    "HashKnownHosts",
    "HostKeyAlgorithms",
    "HostKeyAlias",
    "Hostname",
    "IdentitiesOnly",
    "IdentityAgent",
    "IdentityFile",
    "KexAlgorithms",
    "LocalCommand",
    "LocalForward",
    "LogLevel",
    "MACs",
    "PasswordAuthentication",
    "PKCS11Provider",
    "Port",
    "PreferredAuthentications",
    "ProxyCommand",
    "ProxyJump",
    "PubkeyAcceptedAlgorithms",
    "PubkeyAuthentication",
    "RemoteCommand",
    "RemoteForward",
    "RequestTTY",
    "SendEnv",
    "ServerAliveCountMax",
    "ServerAliveInterval",
    "SetEnv",
    "StrictHostKeyChecking",
    "TCPKeepAlive",
    "UpdateHostKeys",
    "User",
    "UserKnownHostsFile",
];
