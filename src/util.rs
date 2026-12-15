use crate::probe::Probe;

pub fn human(n: u64) -> String {
    const U: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut f = n as f64;
    let mut i = 0usize;
    while f >= 1024.0 && i < U.len() - 1 {
        f /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{f:.2} {}", U[i])
    }
}

pub fn filename_for(p: &Probe) -> String {
    if let Some(f) = &p.filename {
        if !f.is_empty() {
            return sanitize(f);
        }
    }
    url_filename(&p.url)
}

pub fn url_filename(u: &str) -> String {
    let no_frag = u.split('#').next().unwrap_or(u);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let seg = no_query
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    let decoded = percent_decode(seg);
    if decoded.is_empty() || decoded == "." || decoded == ".." {
        "download".to_string()
    } else {
        sanitize(&decoded)
    }
}

pub fn sanitize(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if r#"<>:"/\|?*"#.contains(c) || (c as u32) < 32 {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Windows forbids trailing spaces and dots, and reserves device names.
    let mut out = out.trim().trim_end_matches([' ', '.']).to_string();
    if out.is_empty() {
        return "download".to_string();
    }
    if is_reserved(&out) {
        out.push('_');
    }
    out
}

fn is_reserved(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut v = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                v.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        v.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&v).into_owned()
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}
