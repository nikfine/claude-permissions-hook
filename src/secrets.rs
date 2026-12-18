//! Masks secrets in command text before writing it to the shadow-mode log.
//!
//! Not a guard: catches common forms (`mysql -p…` password, `--password=…`, `*_TOKEN=…`, `Authorization` header,
//! password in a URL, `curl -u user:pass`, known token formats, PEM private keys). The value is replaced with
//! `***`; quotes around it stay, and an unquoted assigned value becomes `'***'`, so the masked command still parses
//! (`$env:X = ***` is a PowerShell syntax error). Whatever isn't caught stays as is.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};

pub const MASK: &str = "***";

/// Index of the assignment rule in `RULES`: an unquoted value there is masked as `'***'`.
const ASSIGNMENT: usize = 3;

/// Patterns: the secret is group `s`; without it, the whole match.
static RULES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // Whole private key.
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
        // mysql clients: password attached to -p.
        r#"(?i)\b(?:mysql|mysqldump|mysqladmin|mysqlimport|mysqlcheck|mysqlsh|mariadb|mariadb-dump|mariadb-admin)(?:\.exe)?\b[^\n|;&]*?\s-p(?P<s>'[^']*'|"[^"]*"|[^\s'"]+)"#,
        // Options carrying a secret: --password=x, --token x.
        r#"(?i)(?:^|\s)--?(?:password|passwd|pass|token|auth-token|access-token|api-key|apikey|secret|client-secret|secret-key|access-key|private-key-passphrase)(?:=|\s+)(?P<s>'[^']*'|"[^"]*"|[^\s'"]+)"#,
        // Assignment: MYSQL_ROOT_PASSWORD=x, $env:GH_TOKEN = "x", -e API_KEY=x. The name starts a word, not inside
        // a search pattern: `grep '^DB_PASSWORD='`, `sed 's/PASSWORD=…'` are left alone.
        // `PASS` only as the whole name or after `_` (`APP_PASS`), not `BYPASS`, `PASSTHRU`.
        r#"(?i)(?:^|[\s;&|(:])(?:[a-z0-9_]*(?:password|passwd|pwd|token|secret|api_?key|access_?key|private_?key|credentials?)[a-z0-9_]*|(?:[a-z0-9_]*_)?pass)\s*=\s*(?P<s>'[^']*'|"[^"]*"|[^\s'";|&)]+)"#,
        // Secret in a URL query string: ?token=x, &api_key=x.
        r##"(?i)[?&](?:token|access_token|api_?key|key|secret|password|passwd|auth|sig|signature)=(?P<s>[^&\s'"#]+)"##,
        // Headers: Authorization: Bearer x, X-Api-Key: x.
        r#"(?i)\b(?:authorization|proxy-authorization|x-api-key|api-key|x-auth-token|private-token|x-access-token|cookie)\s*:\s*(?:(?:bearer|basic|token|digest)\s+)?(?P<s>[^\s'"]+)"#,
        // Password in a URL: scheme://user:pass@host.
        r#"(?i)\b[a-z][a-z0-9+.-]*://[^/\s:@'"]+:(?P<s>[^@\s'"/]+)@"#,
        // curl -u user:pass, --user user:pass: only for curl/wget; `-u` elsewhere means something else (`date -u +%H:%M`).
        r#"(?i)\b(?:curl|wget)(?:\.exe)?\b[^\n|;&]*?(?:\s-u\s*|\s--user[=\s]+)['"]?[^\s:'"]+:(?P<s>[^\s'"]+)"#,
        // Known token formats.
        r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}|sk-ant-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9_-]{20,}|xox[abprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35}|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})",
    ]
    .iter()
    .map(|r| Regex::new(r).expect("secret pattern"))
    .collect()
});

/// Text with secrets masked; with no secrets, the same text without a copy.
pub fn mask(text: &str) -> Cow<'_, str> {
    let mut out = Cow::Borrowed(text);
    for (i, re) in RULES.iter().enumerate() {
        if !re.is_match(&out) {
            continue;
        }
        let replaced = re
            .replace_all(&out, |c: &Captures| {
                let all = c.get(0).expect("match");
                match c.name("s") {
                    Some(s) => {
                        let v = s.as_str();
                        let masked = match v.chars().next() {
                            Some(q @ ('\'' | '"')) => format!("{q}{MASK}{q}"),
                            _ if i == ASSIGNMENT => format!("'{MASK}'"),
                            _ => MASK.to_string(),
                        };
                        format!("{}{masked}{}", &all.as_str()[..s.start() - all.start()], &all.as_str()[s.end() - all.start()..])
                    }
                    None => MASK.to_string(),
                }
            })
            .into_owned();
        out = Cow::Owned(replaced);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::mask;

    #[test]
    fn masks() {
        let cases = [
            ("docker exec dbbox mysql -u root -prootpw mydb -e \"SELECT 1\"", "docker exec dbbox mysql -u root -p*** mydb -e \"SELECT 1\""),
            ("mysqldump -p'a b' db", "mysqldump -p'***' db"),
            ("mysql --password=abc db", "mysql --password=*** db"),
            ("cli --token xyz123 run", "cli --token *** run"),
            ("MYSQL_ROOT_PASSWORD=s3cr3t docker compose up", "MYSQL_ROOT_PASSWORD='***' docker compose up"),
            ("$env:GH_TOKEN = \"abc\"; gh pr list", "$env:GH_TOKEN = \"***\"; gh pr list"),
            ("$env:APP_PASS='hunter2'; python x.py", "$env:APP_PASS='***'; python x.py"),
            ("$env:APP_PASS = $p", "$env:APP_PASS = '***'"),
            ("PASS=x ./run", "PASS='***' ./run"),
            ("docker run -e API_KEY=k1 img", "docker run -e API_KEY='***' img"),
            ("curl -H \"Authorization: Bearer abc.def\" https://x", "curl -H \"Authorization: Bearer ***\" https://x"),
            ("git clone https://user:pa55@github.com/o/r", "git clone https://user:***@github.com/o/r"),
            ("curl -u admin:hunter2 https://x", "curl -u admin:*** https://x"),
            ("curl 'http://x/api/?token=abc&x=1'", "curl 'http://x/api/?token=***&x=1'"),
            ("A=1; DB_PASSWORD=pw php app.php", "A=1; DB_PASSWORD='***' php app.php"),
            ("echo ghp_abcdefghijklmnopqrstuvwxyz0123", "echo ***"),
            ("echo sk-ant-api03-abcdefghijklmnopqrstuv", "echo ***"),
            ("printf '-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----'", "printf '***'"),
        ];
        for (src, want) in cases {
            assert_eq!(mask(src), want, "{src}");
        }
    }

    #[test]
    fn leaves_ordinary_commands() {
        for src in [
            "mkdir -p .claude/tmp",
            "git log -p -1",
            "grep -n \"password\" config.php",
            "docker exec -u root dbbox ls",
            "ssh user@host ls",
            "git status; git push",
            "Get-ChildItem -Path C:/x",
            "echo $TOKEN",
            "grep -E '^DB_PASSWORD=' .env | cut -d= -f2",
            "sed 's/PASSWORD=.*/PASSWORD=x/' a.env",
            "(Get-Content .env) -replace 'PASSWORD=.*', ''",
            "date -u +%H:%M",
            "git diff -u 'C:/a' 'C:/b'",
            "BYPASS=1 make",
            "Start-Process x -PassThru",
        ] {
            assert_eq!(mask(src), src);
        }
    }
}
