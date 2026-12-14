---
{
  "name": "intervals-raw-data",
  "description": "Find read-only Intervals.icu data missing from curated intents. Use discovery before querying an unmapped endpoint or field."
}
---

Name the missing evidence first. Prefer a curated intent when it already answers the question (`annotate_activity` handles writes to completed activities). Use `discover_raw_data` and `query_raw_data` only for an identified read-only gap.

Read [bounded queries](references/query.md) before calling the raw seam. If these tools are disabled, report the gap rather than inventing a substitute.
