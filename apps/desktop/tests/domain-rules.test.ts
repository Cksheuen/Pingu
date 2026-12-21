import test from "node:test";
import assert from "node:assert/strict";
import { compactDomainRules } from "../src/lib/domain-rules.js";
import type { Rule } from "../src/lib/types.js";

const rule = (id: string, rule_type: Rule["rule_type"], match_value: string, outbound: Rule["outbound"] = "direct"): Rule =>
  ({ id, rule_type, match_value, outbound });

test("combines domain runs without crossing exception policies or IP rules", () => {
  const rules = [
    rule("a", "domain", "blocked.example.com", "block"),
    rule("b", "domain_suffix", "example.com"),
    rule("c", "domain", "example.com.cdn.test"),
    rule("d", "ip_cidr", "10.0.0.0/8"),
    rule("e", "domain", "later.test"),
    rule("f", "domain_set", "+.last.test\nexact.test"),
  ];
  assert.deepEqual(compactDomainRules(rules), [
    rules[0],
    rule("b", "domain_set", "+.example.com\nexample.com.cdn.test"),
    rules[3],
    rule("e", "domain_set", "later.test\n+.last.test\nexact.test"),
  ]);
  assert.equal(rules.length, 6);
  assert.deepEqual(compactDomainRules(compactDomainRules(rules)), compactDomainRules(rules));
});
