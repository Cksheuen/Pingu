//! A domain list is a union of exact names and `+.` suffixes with one outbound.
//! It must never infer broader suffixes from similarly named domains.

pub fn normalize(value: &str) -> Result<Vec<String>, String> {
    if value.len() > 2 * 1024 * 1024 {
        return Err("Domain list is too large".into());
    }
    let mut entries = Vec::new();
    for line in value.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let domain = line.strip_prefix("+.").unwrap_or(line);
        if domain.len() > 253 || domain.split('.').any(|label| {
            label.is_empty() || label.len() > 63
                || !label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        }) {
            return Err(format!("Invalid domain list entry: {line}"));
        }
        entries.push(line.to_ascii_lowercase());
    }
    if entries.is_empty() {
        return Err("Domain list requires at least one domain".into());
    }
    // Keep first occurrence order; remove only names already covered by a
    // suffix in this same union. Exact names never cover their subdomains.
    let suffixes: std::collections::HashSet<_> = entries.iter()
        .filter_map(|entry| entry.strip_prefix("+.").map(str::to_owned)).collect();
    let mut seen = std::collections::HashSet::new();
    entries.retain(|entry| {
        let suffix = entry.strip_prefix("+.");
        let mut domain = suffix.unwrap_or(entry.as_str());
        if suffix.is_none() && suffixes.contains(domain) {
            return false;
        }
        while let Some((_, parent)) = domain.split_once('.') {
            if suffixes.contains(parent) {
                return false;
            }
            domain = parent;
        }
        seen.insert(entry.clone())
    });
    Ok(entries)
}

#[cfg(test)]
mod tests;
