# Pipo incident report (template)

File this somewhere private, **not** in this repository's issues: the repo is
public, and the report contains channel names, message IDs, timestamps and
event IDs. A secret gist is unlisted, not access-controlled (anyone with the
URL can read it), so prefer a tracker with real access control. Never paste
tokens or message text.

Title: `[trace] <one line summary>`

## Expected
<!-- What should have happened, e.g. "message posted in Slack #x appears on IRC and Discord". -->

## Observed
<!-- What happened instead, including where it was seen to stop. -->

## Evidence
- Pipo version / commit running:
- Trace file window (UTC):
- Message `pipo_id`(s):

<details><summary>pipo trace-anomalies output (redacted)</summary>

```json
```

</details>

## Suspected hop
<!-- ingress / bus_send / recv / post / outcome, and why. Say if this is a hypothesis. -->

## Reproduction
<!-- Redacted Slack event payload or other input a test can replay. Never paste tokens. -->

## Notes for the fixer
- Start by writing a failing test that replays the input above.
- Open a PR; do not merge it.
