//! The hosts in the user's OpenSSH configuration (`~/.ssh/config`), to
//! suggest in forms. Only what a form can hold is read; a host reached in a
//! way xcmd can't (a `ProxyCommand`, more than one jump) is left out.

use std::path::Path;

use super::auth::home;
use super::tunnel::Hop;

/// A host of the configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    /// What the user calls it (`ssh build`).
    pub alias: String,
    pub server: Hop,
    pub identity_file: Option<String>,
    /// The one it is reached through (`ProxyJump`), and its key.
    pub jump: Option<(Hop, Option<String>)>,
}

/// Options for the hosts that match some patterns.
#[derive(Clone, Debug, Default)]
struct Block {
    /// None: for all (what is before the first `Host`).
    patterns: Option<Vec<String>>,
    /// Keys in lower case.
    options: Vec<(String, String)>,
}

/// The hosts named in `~/.ssh/config`. What can't be read is as if it
/// weren't there: they are only suggestions.
pub fn hosts() -> Vec<Host> {
    let Some(ssh) = home().map(|home| home.join(".ssh")) else { return Vec::new() };
    let user = ["USER", "USERNAME"].into_iter().find_map(|v| std::env::var(v).ok()).unwrap_or_default();
    let mut blocks = vec![Block::default()];
    read(&ssh.join("config"), &ssh, 0, &mut blocks);
    all(&blocks, &user)
}

fn read(path: &Path, ssh: &Path, depth: usize, blocks: &mut Vec<Block>) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    parse(&text, blocks, &mut |pattern, blocks| {
        if depth < 8 {
            for file in included(pattern, ssh) {
                read(&file, ssh, depth + 1, blocks);
            }
        }
    });
}

/// The files `Include` names: in `~/.ssh` unless absolute, perhaps with
/// `*` and `?` in the name.
fn included(pattern: &str, ssh: &Path) -> Vec<std::path::PathBuf> {
    let path = match pattern.strip_prefix("~/") {
        Some(rest) => home().unwrap_or_default().join(rest),
        None => ssh.join(pattern),
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !name.contains(['*', '?']) {
        return vec![path];
    }
    let Some(Ok(entries)) = path.parent().map(std::fs::read_dir) else { return Vec::new() };
    let mut files: Vec<_> = entries.flatten().filter(|e| glob(&name, &e.file_name().to_string_lossy())).map(|e| e.path()).collect();
    files.sort();
    files
}

/// Adds what `text` says to `blocks`, whose last one it goes on with.
fn parse(text: &str, blocks: &mut Vec<Block>, include: &mut dyn FnMut(&str, &mut Vec<Block>)) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, rest) = line.split_once(|c: char| c.is_whitespace() || c == '=').unwrap_or((line, ""));
        let words = words(rest.trim_start_matches(|c: char| c.is_whitespace() || c == '='));
        let Some(first) = words.first().cloned() else { continue };
        match key.to_ascii_lowercase().as_str() {
            "host" => blocks.push(Block { patterns: Some(words), options: Vec::new() }),
            "match" if first.eq_ignore_ascii_case("all") => blocks.push(Block::default()),
            // Its conditions aren't known here: for no host.
            "match" => blocks.push(Block { patterns: Some(Vec::new()), options: Vec::new() }),
            "include" => {
                let going = blocks.last().map(|b| b.patterns.clone()).unwrap_or_default();
                for pattern in &words {
                    include(pattern, blocks);
                }
                blocks.push(Block { patterns: going, options: Vec::new() });
            }
            key => {
                if let Some(block) = blocks.last_mut() {
                    block.options.push((key.to_owned(), first));
                }
            }
        }
    }
}

/// The words of an option's value, some perhaps in quotes.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() && !rest.starts_with('#') {
        let (word, after) = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
            None => rest.split_once(char::is_whitespace).unwrap_or((rest, "")),
        };
        words.push(word.to_owned());
        rest = after.trim_start();
    }
    words
}

/// Whether `text` is what `pattern` says, with `*` and `?`.
fn glob(pattern: &str, text: &str) -> bool {
    match (pattern.chars().next(), text.chars().next()) {
        (None, None) => true,
        (Some('*'), _) => glob(&pattern[1..], text) || text.chars().next().is_some_and(|c| glob(pattern, &text[c.len_utf8()..])),
        (Some(p), Some(t)) if p == '?' || p == t => glob(&pattern[p.len_utf8()..], &text[t.len_utf8()..]),
        _ => false,
    }
}

impl Block {
    fn is_for(&self, alias: &str) -> bool {
        let Some(patterns) = &self.patterns else { return true };
        let hit = |p: &str| glob(&p.to_lowercase(), &alias.to_lowercase());
        patterns.iter().any(|p| !p.starts_with('!') && hit(p)) && !patterns.iter().filter_map(|p| p.strip_prefix('!')).any(hit)
    }
}

/// The value of an option for `alias`: the first there is.
fn option<'a>(blocks: &'a [Block], alias: &str, key: &str) -> Option<&'a str> {
    blocks.iter().filter(|b| b.is_for(alias)).flat_map(|b| &b.options).find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Where `alias` is, as whom and with which key; `user` and `port` win over
/// what the configuration says.
fn server(blocks: &[Block], alias: &str, me: &str, user: Option<&str>, port: Option<u16>) -> Option<(Hop, Option<String>)> {
    let host = option(blocks, alias, "hostname").map_or_else(|| alias.to_owned(), |h| h.replace("%h", alias));
    let user = user.or_else(|| option(blocks, alias, "user")).unwrap_or(me);
    let port = match port {
        Some(port) => port,
        None => option(blocks, alias, "port").map_or(Some(22), |p| p.parse().ok())?,
    };
    // (With other tokens, which file it is isn't known here.)
    let key = option(blocks, alias, "identityfile").map(|f| f.replace("%d", "~")).filter(|f| !f.contains('%') && !f.eq_ignore_ascii_case("none"));
    Some((Hop::new(user, &host, port).ok()?, key))
}

fn host(blocks: &[Block], alias: &str, me: &str) -> Option<Host> {
    let (server_, identity_file) = server(blocks, alias, me, None, None)?;
    let set = |alias: &str, key: &str| option(blocks, alias, key).filter(|v| !v.eq_ignore_ascii_case("none")).map(str::to_owned);
    if set(alias, "proxycommand").is_some() {
        return None;
    }
    let jump = match set(alias, "proxyjump") {
        None => None,
        Some(jump) => {
            // `[user@]host[:port]`, where the host may be one of these.
            let jump = jump.strip_prefix("ssh://").unwrap_or(&jump).to_owned();
            let (user, address) = jump.rsplit_once('@').map_or((None, jump.as_str()), |(u, a)| (Some(u), a));
            let (via, port) = match address.rsplit_once(':') {
                Some((h, p)) if !h.contains(':') || h.ends_with(']') => (h, Some(p.parse().ok()?)),
                _ => (address, None),
            };
            let via = via.trim_matches(['[', ']']);
            // Only one is possible.
            if jump.contains(',') || set(via, "proxyjump").is_some() || set(via, "proxycommand").is_some() {
                return None;
            }
            Some(server(blocks, via, me, user, port)?)
        }
    };
    Some(Host { alias: alias.to_owned(), server: server_, identity_file, jump })
}

/// Every host named without wildcards, in the order they come.
fn all(blocks: &[Block], me: &str) -> Vec<Host> {
    let mut hosts: Vec<Host> = Vec::new();
    for alias in blocks.iter().filter_map(|b| b.patterns.as_ref()).flatten().filter(|p| !p.contains(['*', '?', '!'])) {
        if !hosts.iter().any(|h| h.alias == *alias) {
            hosts.extend(host(blocks, alias, me));
        }
    }
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_text(text: &str) -> Vec<Host> {
        let mut blocks = vec![Block::default()];
        parse(text, &mut blocks, &mut |name, blocks| {
            assert_eq!(name, "work.conf");
            parse("Host office\n  HostName office.example.com\n", blocks, &mut |_, _| ());
        });
        all(&blocks, "me")
    }

    #[test]
    fn hosts_of_an_openssh_configuration() {
        let hosts = read_text(
            r#"
            # The first value for a host is the one that counts.
            Include work.conf
            Host build
                HostName build.example.com
                User alice
                Port 2222
                IdentityFile "~/.ssh/id build"
            Host inner inner2
                HostName %h.internal
                ProxyJump build
            Host direct
                hostname=10.0.0.5
                ProxyJump none
            Host elsewhere
                ProxyJump bob@jump.example.com:2200
            Host far
                ProxyJump one,two
            Host twice
                ProxyJump inner
            Host odd
                ProxyCommand nc %h %p
            Match host build exec "true"
                User nobody
            Host *.example.com !build
                User wild
            Host *
                User everyone
                IdentityFile ~/.ssh/%h
            "#,
        );
        let find = |alias: &str| hosts.iter().find(|h| h.alias == alias);
        let names: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(names, ["office", "build", "inner", "inner2", "direct", "elsewhere"], "not those that can't be reached, nor patterns");
        let build = find("build").unwrap();
        assert_eq!((build.server.name().as_str(), build.identity_file.as_deref()), ("alice@build.example.com:2222", Some("~/.ssh/id build")));
        assert_eq!(find("office").unwrap().server.name(), "everyone@office.example.com");
        let inner = find("inner").unwrap();
        assert_eq!(inner.server.name(), "everyone@inner.internal");
        assert_eq!(inner.identity_file, None, "a key it can't tell");
        assert_eq!(inner.jump, Some((build.server.clone(), build.identity_file.clone())));
        assert_eq!((find("direct").unwrap().server.host.as_str(), &find("direct").unwrap().jump), ("10.0.0.5", &None));
        assert_eq!(find("elsewhere").unwrap().jump.as_ref().unwrap().0.name(), "bob@jump.example.com:2200");
        assert_eq!(read_text("Host plain\n")[0].server.name(), "me@plain", "as `ssh` does");
        assert!(read_text("").is_empty());
    }
}
