use regex::Regex;
use std::cmp::Ordering;
use std::sync::OnceLock;

/// 判断字符串是否为精确 semver 版本（可带预发布与构建号）。
pub fn is_exact_version(value: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$").unwrap()
    })
    .is_match(value.trim())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<String>,
}

fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let cleaned = raw.trim().trim_start_matches(['v', 'V']);
    let no_build = cleaned.split('+').next().unwrap_or(cleaned);
    let (core, pre_str) = match no_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (no_build, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    if nums.len() != 3 {
        return None;
    }
    let major = nums[0].parse().ok()?;
    let minor = nums[1].parse().ok()?;
    let patch = nums[2].parse().ok()?;
    let pre = match pre_str {
        Some(p) if !p.is_empty() => p.split('.').map(|s| s.to_string()).collect(),
        _ => Vec::new(),
    };
    Some(ParsedVersion {
        major,
        minor,
        patch,
        pre,
    })
}

fn cmp_parsed(a: &ParsedVersion, b: &ParsedVersion) -> Ordering {
    let core = (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch));
    if core != Ordering::Equal {
        return core;
    }
    match (a.pre.is_empty(), b.pre.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for i in 0..a.pre.len().min(b.pre.len()) {
                let an = a.pre[i].parse::<u64>();
                let bn = b.pre[i].parse::<u64>();
                let ord = match (an, bn) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => a.pre[i].cmp(&b.pre[i]),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.pre.len().cmp(&b.pre.len())
        }
    }
}

pub fn compare_versions(left: &str, right: &str) -> Ordering {
    match (parse_version(left), parse_version(right)) {
        (Some(a), Some(b)) => cmp_parsed(&a, &b),
        _ => Ordering::Equal,
    }
}

pub fn is_newer(remote: &str, local: &str) -> bool {
    if remote.trim().is_empty() || local.trim().is_empty() {
        return false;
    }
    compare_versions(remote, local) == Ordering::Greater
}

/// 严格对齐 DSH 内核 semver（7.8.6, `includePrerelease: true`）范围判断：
/// - 预发布版本按正常先后顺序参与比较，不需要同号预发布比较项。
/// - `^`、`~`、x 通配与不完整版本的边界补 `-0`（`^0.4` -> `>=0.4.0-0 <0.5.0-0`；`^0.4.0` 下界不带 `-0`）。
/// - 范围无法解析时返回 `None`（视为未知，不据此拦截）。
pub fn satisfies_range(version: &str, range: &str) -> Option<bool> {
    if range.trim().is_empty() {
        return Some(true);
    }
    if version.trim().is_empty() {
        return None;
    }
    let mut unknown = false;
    for alt in range.split("||") {
        match satisfies_comparators(version, alt.trim()) {
            Some(true) => return Some(true),
            Some(false) => {}
            None => unknown = true,
        }
    }
    if unknown {
        None
    } else {
        Some(false)
    }
}

fn satisfies_comparators(version: &str, comparators: &str) -> Option<bool> {
    static HYPHEN_RE: OnceLock<Regex> = OnceLock::new();
    static SPACE_OP_RE: OnceLock<Regex> = OnceLock::new();

    let mut parsed = Vec::new();
    let hyphen_re = HYPHEN_RE.get_or_init(|| Regex::new(r"^(?<low>\S+)\s+-\s+(?<high>\S+)$").unwrap());
    if let Some(cap) = hyphen_re.captures(comparators) {
        let low = parse_comparator(&cap["low"], true)?;
        let high = parse_comparator(&format!("<={}", &cap["high"]), false)?;
        parsed.extend(low);
        parsed.extend(high);
    } else {
        let space_re =
            SPACE_OP_RE.get_or_init(|| Regex::new(r"(<=?|>=?|=|\^|~)\s+").unwrap());
        let normalized = space_re.replace_all(comparators, "$1");
        for token in normalized.split_whitespace() {
            let pieces = parse_comparator(token, false)?;
            parsed.extend(pieces);
        }
    }

    if parsed.is_empty() {
        return Some(true);
    }
    let target = parse_version(version)?;
    for (op, bound) in parsed {
        let bv = parse_version(&bound)?;
        let ord = cmp_parsed(&target, &bv);
        let ok = match op.as_str() {
            ">=" => matches!(ord, Ordering::Greater | Ordering::Equal),
            ">" => ord == Ordering::Greater,
            "<=" => matches!(ord, Ordering::Less | Ordering::Equal),
            "<" => ord == Ordering::Less,
            _ => ord == Ordering::Equal,
        };
        if !ok {
            return Some(false);
        }
    }
    Some(true)
}

fn parse_comparator(token: &str, hyphen_low: bool) -> Option<Vec<(String, String)>> {
    static COMP_RE: OnceLock<Regex> = OnceLock::new();
    let t = token.trim();
    if t.is_empty() || matches!(t, "*" | "x" | "X") {
        return Some(Vec::new());
    }
    let re = COMP_RE
        .get_or_init(|| Regex::new(r"^(?<op>>=?|<=?|\^|~|=)?v?(?<ver>[\dXx*][\w.+*-]*)$").unwrap());
    let cap = re.captures(t)?;
    let mut op = cap.name("op").map(|m| m.as_str()).unwrap_or("").to_string();
    let raw = cap["ver"].split('+').next().unwrap_or(&cap["ver"]);
    let (core_s, pre_s) = match raw.split_once('-') {
        Some((c, p)) => (c, format!("-{p}")),
        None => (raw, String::new()),
    };
    let mut numbers: Vec<u64> = Vec::new();
    let mut wildcard: Option<usize> = None;
    for (idx, part) in core_s.split('.').enumerate() {
        if matches!(part, "x" | "X" | "*") {
            wildcard = Some(idx);
            break;
        }
        numbers.push(part.parse().ok()?);
    }
    let significant = wildcard.unwrap_or(numbers.len());
    if significant == 0 || significant > 3 || (!pre_s.is_empty() && significant < 3) {
        return None;
    }
    let major = *numbers.first().unwrap_or(&0);
    let minor = *numbers.get(1).unwrap_or(&0);
    let patch = *numbers.get(2).unwrap_or(&0);
    let exact = format!("{major}.{minor}.{patch}{pre_s}");
    let next_major = format!("{}.0.0-0", major + 1);
    let next_minor = format!("{major}.{}.0-0", minor + 1);
    let next_patch = format!("{major}.{minor}.{}-0", patch + 1);

    if hyphen_low {
        op = ">=".to_string();
    }
    if op == "=" {
        op.clear();
    }

    let bounds = match (op.as_str(), significant) {
        (">=", 3) => vec![(">=", exact)],
        (">=", 2) => vec![(">=", format!("{major}.{minor}.0-0"))],
        (">=", _) => vec![(">=", format!("{major}.0.0-0"))],
        (">", 3) => vec![(">", exact)],
        (">", 2) => vec![(">=", next_minor)],
        (">", _) => vec![(">=", next_major)],
        ("<", 3) => vec![("<", exact)],
        ("<", 2) => vec![("<", format!("{major}.{minor}.0-0"))],
        ("<", _) => vec![("<", format!("{major}.0.0-0"))],
        ("<=", 3) => vec![("<=", exact)],
        ("<=", 2) => vec![("<", next_minor)],
        ("<=", _) => vec![("<", next_major)],
        ("^", 1) => vec![(">=", format!("{major}.0.0-0")), ("<", next_major)],
        ("^", 2) => vec![
            (">=", format!("{major}.{minor}.0-0")),
            ("<", if major == 0 { next_minor } else { next_major }),
        ],
        ("^", _) => vec![
            (">=", exact),
            (
                "<",
                if major == 0 && minor == 0 {
                    next_patch
                } else if major == 0 {
                    next_minor
                } else {
                    next_major
                },
            ),
        ],
        ("~", 1) => vec![(">=", format!("{major}.0.0-0")), ("<", next_major)],
        ("~", 2) => vec![(">=", format!("{major}.{minor}.0-0")), ("<", next_minor)],
        ("~", _) => vec![(">=", exact), ("<", next_minor)],
        ("", 1) => vec![(">=", format!("{major}.0.0-0")), ("<", next_major)],
        ("", 2) => vec![(">=", format!("{major}.{minor}.0-0")), ("<", next_minor)],
        ("", _) => vec![("=", exact)],
        _ => return None,
    };

    Some(
        bounds
            .into_iter()
            .map(|(o, v)| (o.to_string(), v))
            .collect(),
    )
}

pub fn npm_reference(name: &str, spec: &str) -> Result<(String, String), String> {
    if !spec.to_ascii_lowercase().starts_with("npm:") {
        return Ok((name.to_string(), spec.to_string()));
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^npm:(?<name>(?:@[^/@]+/)?[^/@]+)(?:@(?<spec>.+))?$").unwrap());
    let cap = re
        .captures(spec)
        .ok_or_else(|| format!("npm 别名无效：{name}"))?;
    let target_name = cap["name"].to_string();
    let target_spec = cap
        .name("spec")
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "latest".to_string());
    Ok((target_name, target_spec))
}

pub fn is_local_spec(spec: &str) -> bool {
    let lower = spec.trim().to_ascii_lowercase();
    lower.starts_with("link:") || lower.starts_with("file:") || lower.starts_with("workspace:")
}

pub fn is_git_spec(spec: &str) -> bool {
    let lower = spec.trim().to_ascii_lowercase();
    lower.starts_with("github:") || lower.starts_with("git+") || lower.contains("github.com")
}

pub fn spec_updatable(spec: &str) -> bool {
    let value = spec.trim();
    if value.is_empty() || is_local_spec(value) {
        return false;
    }
    if is_git_spec(value) {
        if let Some((_base, ref_part)) = value.split_once('#') {
            static PIN_RE: OnceLock<Regex> = OnceLock::new();
            let re = PIN_RE
                .get_or_init(|| Regex::new(r"^(?:[0-9a-fA-F]{7,40}|v?\d+(?:\.\d+)+.*)$").unwrap());
            return !re.is_match(ref_part);
        }
        return true;
    }
    let check_spec = if value.to_ascii_lowercase().starts_with("npm:") {
        npm_reference("", value)
            .map(|(_, s)| s)
            .unwrap_or_else(|_| value.to_string())
    } else {
        value.to_string()
    };
    !is_exact_version(&check_spec)
}

pub fn floating_spec(spec: &str, version: &str) -> String {
    let clean = version.trim().trim_start_matches(['v', 'V']);
    if spec.to_ascii_lowercase().starts_with("npm:") {
        if let Ok((name, _)) = npm_reference("", spec) {
            return format!("npm:{name}@^{clean}");
        }
    }
    format!("^{clean}")
}

pub fn valid_spec(spec: &str) -> bool {
    let s = spec.trim();
    if s.is_empty() || s.len() > 300 || s.starts_with('-') || is_local_spec(s) {
        return false;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9@/._:#^~*+<>=| -]+$").unwrap())
        .is_match(s)
}
