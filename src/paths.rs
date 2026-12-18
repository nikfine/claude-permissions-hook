//! Paths without touching the file system: Windows, POSIX, MSYS (`/c/...`).

/// `/x`, `\x`, `C:/x`, `C:\x`, `//server/x`.
pub fn is_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/') || p.starts_with('\\') || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\'))
}

/// `C:` or `C:dir` — relative to the drive's current directory.
pub fn is_drive_relative(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && !is_absolute(p)
}

/// Separators are `/`, no `.`, `..` or repeated `/`; never go above the root.
pub fn clean(p: &str) -> String {
    let p = p.replace('\\', "/");
    let unc = p.starts_with("//");
    let (prefix, rest) = if unc {
        ("//", &p[2..])
    } else if let Some(rest) = p.strip_prefix('/') {
        ("/", rest)
    } else {
        ("", &p[..])
    };
    let mut parts: Vec<&str> = Vec::new();
    let absolute = !prefix.is_empty() || is_absolute(&p);
    for (i, seg) in rest.split('/').enumerate() {
        match seg {
            "" | "." => {}
            ".." => {
                // Drive `C:` is a root, it is not stripped.
                let at_root = parts.is_empty() || (absolute && parts.len() == 1 && i > 0 && parts[0].ends_with(':'));
                if !at_root && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let mut out = format!("{prefix}{}", parts.join("/"));
    if out.len() == 2 && out.ends_with(':') {
        out.push('/');
    }
    if out.is_empty() {
        out.push('.');
    }
    out
}

pub fn join(base: &str, rel: &str) -> String {
    if is_absolute(rel) {
        clean(rel)
    } else {
        clean(&format!("{base}/{rel}"))
    }
}

/// Path for reading a file: on Windows MSYS `/c/x` → `C:/x`.
pub fn to_native(p: &str) -> String {
    let b = p.as_bytes();
    if cfg!(windows) && b.len() >= 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/') {
        return format!("{}:{}", (b[1] as char).to_ascii_uppercase(), if b.len() == 2 { "/" } else { &p[2..] });
    }
    p.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans() {
        assert_eq!(clean(r"C:\a\.\b\..\c\"), "C:/a/c");
        assert_eq!(clean("C:/.."), "C:/");
        assert_eq!(clean("/a/../../b"), "/b");
        assert_eq!(clean("a/../../b"), "../b");
        assert_eq!(clean("//srv/share/x/.."), "//srv/share");
    }

    #[test]
    fn joins() {
        assert_eq!(join("C:/p/q", "sub/../x"), "C:/p/q/x");
        assert_eq!(join("C:/p/q", r"D:\y"), "D:/y");
        assert_eq!(join("/c/p", ".."), "/c");
        assert!(is_drive_relative("C:x"));
        assert!(!is_drive_relative("C:/x"));
    }
}
