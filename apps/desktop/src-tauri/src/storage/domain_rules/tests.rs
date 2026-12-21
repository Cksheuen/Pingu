use super::*;

#[test]
fn removes_covered_entries_without_broadening_exact_names_or_cdn_aliases() {
    let entries = normalize("api.example.com\n+.example.com\n+.nested.example.com\nExample.COM\nexample.com.cdn.test\nlogin.cdn.test\nchild.login.cdn.test\n+.example.com\n").unwrap();
    assert_eq!(entries, vec!["+.example.com", "example.com.cdn.test", "login.cdn.test", "child.login.cdn.test"]);
}

#[test]
fn rejects_wildcards_and_rule_injection_instead_of_broadening_routes() {
    for input in ["", "*.example.com", "example.com,DIRECT", "https://example.com", "+.com..test", "foo bar.test", "+."] {
        assert!(normalize(input).is_err(), "accepted {input}");
    }
}
