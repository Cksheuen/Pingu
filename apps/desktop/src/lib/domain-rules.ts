import type { Rule } from "./types.js";

const domainType = (type: Rule["rule_type"]) =>
  type === "domain" || type === "domain_suffix" || type === "domain_set";

/** Merge only adjacent domain rules with the same outbound. Crossing another
 * policy or an IP/GeoSite rule could change first-match routing behavior. */
export function compactDomainRules(rules: Rule[]): Rule[] {
  const result: Rule[] = [];
  for (let index = 0; index < rules.length;) {
    const first = rules[index];
    if (!domainType(first.rule_type)) {
      result.push(first);
      index++;
      continue;
    }
    let end = index + 1;
    while (end < rules.length && domainType(rules[end].rule_type) && rules[end].outbound === first.outbound) end++;
    result.push(end === index + 1 ? first : {
      ...first,
      rule_type: "domain_set",
      match_value: rules.slice(index, end).map(rule =>
        rule.rule_type === "domain_suffix" ? `+.${rule.match_value}` : rule.match_value
      ).join("\n"),
    });
    index = end;
  }
  return result;
}
