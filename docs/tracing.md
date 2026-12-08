# Tracing message hops

Pipo can record, per message, each hop it takes through the bridge. It is off
unless `PIPO_TRACE_FILE` is set. Message text is never recorded, only kind and length, and
anything token-shaped is redacted.

| Variable | Meaning |
|---|---|
| `PIPO_TRACE_FILE` | JSONL file to append to. Unset = tracing off. |
| `PIPO_TRACE_MAX_BYTES` | Rotate to `<file>.1` past this size (default 5 MiB). |

## Turning it on

On the deploy host the environment comes from `~pipo/etc/pipo.env`, which the
unit loads through `EnvironmentFile=`. `deploy/install.sh` creates it once with
`PIPO_TRACE_FILE=<home>/state/trace.jsonl` and never overwrites it. Edit it as
the `pipo` user, then `sudo systemctl restart pipo.service`. Any other
per-host variable goes in the same file.

The continuous-deploy job only replaces the binary, so a change to
`deploy/pipo.service` or `deploy/install.sh` reaches an already-installed host
only by re-running `sudo ./deploy/install.sh` (idempotent; it keeps your
`pipo.env`) or, for a unit-only change, copying the unit and running
`systemctl daemon-reload`.

## Events

One JSON object per line: `ts`, `hop`, `transport`, `pipo_id`, `outcome`, `detail`.

| hop | meaning |
|---|---|
| `ingress` | Slack delivered an event (`detail` has subtype / whether it has a `bot_id`). `error` = pipo failed handling it, or couldn't parse a websocket message at all (quoted values are removed from the parse error). |
| `bus_send` | A transport put a message on a bus. `error` = no bus for the channel, or no receivers. |
| `recv` | A transport took a message off a bus. `lagged` = it fell behind and lost messages. |
| `post` | Slack failed to post a relayed message. |
| `outcome` | A transport deliberately did not relay a message (`dropped`, with the reason). |

Outcomes `error`, `dropped` and `lagged` are *problems*. Successful per-transport
delivery is not yet recorded, so "a message produced no problems" does not prove
it arrived; it only means no hop reported a failure.

## Finding what went wrong

```bash
pipo trace-anomalies /path/to/trace.jsonl     # or set PIPO_TRACE_FILE
```

prints, as JSON, every message with a problem along with all of its events,
oldest first. Events with no `pipo_id` (a lagged receiver cannot know what it
lost) are listed on their own. To look at one message directly:

```bash
jq -c 'select(.pipo_id == 1234)' /path/to/trace.jsonl
```

## Filing a report

File an issue in the private repository `nemored/pipo-incidents` using its
"Pipo misbehaved" template (a copy of the fields is in
`docs/incident-report-template.md`). It asks for the anomaly output and the
expected behavior so a fresh session can reproduce from the report alone.
Don't use this repository's issues: it is public. Check the output for
anything private first.
