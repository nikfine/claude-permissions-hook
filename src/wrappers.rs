//! Where a wrapper (`docker run …`) ends and the inner command starts, by the table in `wrappers.toml`.
//! Design: docs/design/rules.md#wrappers-and-nested-rules.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;

use crate::model::{Piece, Word};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    alias: HashMap<String, String>,
    level: Vec<Spec>,
    wrapper: Vec<Spec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    /// Program and subcommands: `docker compose exec`.
    paths: Vec<String>,
    /// Words between the flags and the inner command: image, container, service.
    #[serde(default)]
    positional: usize,
    #[serde(default)]
    flags: Vec<String>,
    #[serde(default)]
    value: Vec<String>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| toml::from_str(include_str!("wrappers.toml")).expect("built-in wrappers.toml"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Split {
    /// Not a wrapper from the table, or there is no inner command (`docker ps`, `docker run img`).
    None,
    /// A flag that is not in the table: where the inner command starts is unknown.
    UnknownFlag { wrapper: String, flag: String },
    Inner {
        /// `docker run`, `docker compose exec`.
        wrapper: String,
        /// Index of the first argument after the wrapper (equals the argument count if only `--entrypoint` is given).
        at: usize,
        /// The inner command, never empty.
        argv: Vec<Word>,
    },
}

pub fn split(base: &str, args: &[Word]) -> Split {
    if !matches!(base, "docker" | "podman" | "docker-compose") {
        return Split::None; // do not parse the table for every command
    }
    let t = table();
    let mut path = t.alias.get(base).cloned().unwrap_or_else(|| base.to_string());
    let mut i = 0;
    loop {
        let find = |list: &'static [Spec]| list.iter().find(|s| s.paths.contains(&path));
        let (spec, wrapper) = match (find(&t.wrapper), find(&t.level)) {
            (Some(s), _) => (s, true),
            (None, Some(s)) => (s, false),
            (None, None) => return Split::None,
        };
        let (at, entrypoint) = match options(args, i, spec) {
            Options::At(at, entrypoint) => (at, entrypoint),
            Options::End => return Split::None,
            Options::Unknown(flag) => return Split::UnknownFlag { wrapper: path, flag },
        };
        if wrapper {
            let at = (at + spec.positional).min(args.len());
            // An empty `--entrypoint ""` resets the image's one.
            let mut argv: Vec<Word> = entrypoint.into_iter().filter(|w| !w.pieces.is_empty() && w.literal().as_deref() != Some("")).collect();
            argv.extend(args[at..].iter().cloned());
            return if argv.is_empty() { Split::None } else { Split::Inner { wrapper: path, at, argv } };
        }
        let Some(sub) = args[at].literal() else { return Split::None };
        path = format!("{path} {sub}");
        i = at + 1;
    }
}

enum Options {
    /// Index of the first word after the flags and the value of `--entrypoint`.
    At(usize, Option<Word>),
    Unknown(String),
    /// No words after the flags.
    End,
}

fn options(args: &[Word], from: usize, spec: &Spec) -> Options {
    let takes_none = |f: &str| spec.flags.iter().any(|x| x == f);
    let takes_value = |f: &str| spec.value.iter().any(|x| x == f);
    let mut entrypoint = None;
    let mut i = from;
    while let Some(w) = args.get(i) {
        // The literal beginning is enough for `--name=$X`, `-v$PWD:/x`.
        let lead = match w.pieces.first() {
            Some(Piece::Lit(s)) if s.starts_with('-') && (s.len() > 1 || w.pieces.len() > 1) => s.as_str(),
            _ => return Options::At(i, entrypoint),
        };
        let whole = w.pieces.len() == 1;
        if lead == "--" && whole {
            return if i + 1 < args.len() { Options::At(i + 1, entrypoint) } else { Options::End };
        }
        let mut step = 1;
        if lead.starts_with("--") {
            if let Some((name, value)) = lead.split_once('=') {
                if name == "--entrypoint" {
                    let mut pieces = vec![Piece::Lit(value.to_string())];
                    pieces.extend(w.pieces[1..].iter().cloned());
                    pieces.retain(|p| *p != Piece::Lit(String::new()));
                    entrypoint = Some(Word { raw: w.raw.clone(), pieces, glob: w.glob });
                }
            } else if !whole {
                return Options::Unknown(w.display());
            } else if takes_value(lead) {
                if lead == "--entrypoint" {
                    entrypoint = args.get(i + 1).cloned();
                }
                step = 2;
            } else if !takes_none(lead) {
                return Options::Unknown(lead.to_string());
            }
        } else {
            // A cluster: `-it`, `-itv x:y`, `-eA=1`.
            let mut closed = false;
            for (k, c) in lead.char_indices().skip(1) {
                let rest = &lead[k + c.len_utf8()..];
                let f = format!("-{c}");
                if takes_value(&f) {
                    step = if rest.is_empty() && whole { 2 } else { 1 };
                    closed = true;
                } else if !takes_none(&f) {
                    return Options::Unknown(if lead.chars().count() > 2 { format!("{f} (in {lead})") } else { f });
                } else if rest.starts_with('=') {
                    closed = true; // `-d=false`
                }
                if closed {
                    break;
                }
            }
            if !closed && !whole {
                return Options::Unknown(w.display());
            }
        }
        i += step;
    }
    Options::End
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `docker … ( inner )`, `?flag` for an unknown flag, `-` for no inner command.
    fn show(cmd: &str) -> String {
        let words: Vec<Word> = cmd.split(' ').map(Word::lit).collect();
        let text = |w: &[Word]| w.iter().map(Word::display).collect::<Vec<_>>().join(" ");
        match split(&words[0].display(), &words[1..]) {
            Split::None => "-".into(),
            Split::UnknownFlag { flag, .. } => format!("?{flag}"),
            Split::Inner { argv, .. } => text(&argv),
        }
    }

    #[test]
    fn table_is_consistent() {
        let t = table();
        for s in t.level.iter().chain(&t.wrapper) {
            assert!(!s.paths.is_empty());
            for f in &s.flags {
                assert!(f.starts_with('-') && !s.value.contains(f), "{:?}: {f}", s.paths);
            }
            assert!(s.value.iter().all(|f| f.starts_with('-')));
        }
    }

    #[test]
    fn border() {
        assert_eq!(show("docker run --rm --init --volumes-from X dev-linux bash /opt/test.sh"), "bash /opt/test.sh");
        assert_eq!(show("docker run -itv /a:/b -eA=1 -p80:80 --name=n img ls -la"), "ls -la");
        assert_eq!(show("docker run -d=false --rm=true img ls"), "ls");
        assert_eq!(show("docker container run --rm img ls"), "ls");
        assert_eq!(show("docker exec -it -u root box sh -c x"), "sh -c x");
        assert_eq!(show("docker --context c exec box ls"), "ls");
        assert_eq!(show("docker run --entrypoint sh img -c x"), "sh -c x");
        assert_eq!(show("docker run --entrypoint=sh img"), "sh");
        assert_eq!(show("podman run --rm img ls"), "ls");
    }

    #[test]
    fn compose() {
        assert_eq!(show("docker compose exec box ls"), "ls");
        assert_eq!(show("docker compose -f a.yml -p x exec -T box ls"), "ls");
        assert_eq!(show("docker-compose -f a.yml run --rm box ls"), "ls");
        assert_eq!(show("docker compose up -d"), "-");
    }

    #[test]
    fn no_inner_command() {
        for c in ["docker", "docker ps -a", "docker run --rm img", "docker rm -f x", "docker --version"] {
            assert_eq!(show(c), "-", "{c}");
        }
    }

    #[test]
    fn unknown_flag() {
        assert_eq!(show("docker run --rm --brand-new x img ls"), "?--brand-new");
        assert_eq!(show("docker run -iZ img ls"), "?-Z (in -iZ)");
        // With `=` the value is in the same word: the border is clear anyway.
        assert_eq!(show("docker run --brand-new=x img ls"), "ls");
    }
}
