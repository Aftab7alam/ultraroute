# Metadata, verdicts and readiness — verification

This document records how the model-catalog honesty work was verified, and
what must be checked by hand against a live router. It is written so that a
later reader can tell automated evidence from manual steps: nothing below
claims a live-provider result that was not actually run.

## Commands (repo root)

```bash
npm run typecheck   # backend tsc + frontend tsc — clean
npm test            # node --test, 395 tests / 60 suites — 395 pass, 0 fail
npm run build       # backend tsc emit + frontend Vite build — success
```

Last run: 2026-12-11. No new dependencies were added; every test that talks to
a provider-shaped API injects a fake `fetch` and uses a temporary `DATA_DIR`.

## Honesty rules encoded in the code

- Every metadata field is `{ value, source, fetchedAt }`; `source` is one of
  `probe | provider | static | catalog | unknown`. A missing value is `null`
  and renders as the literal word `unknown` — never as a default.
- Precedence is `probe > provider > static > catalog`; a weaker source cannot
  overwrite a stronger one, an equal source refreshes the value and timestamp.
- A capability with no evidence is `null` ("not verified"), which is different
  from `supported: false` ("unsupported"). A failed/inconclusive probe never
  writes `false`.
- A "pass" means the provider answered with the expected shape. A skip is
  recorded as a skip (`not_configured`, `not_applicable`, `probe_mismatch`),
  never as a red failure and never as a reason to disable the model.
- Secrets are never returned in full: `maskSecret` keeps the first 6 and last 4
  characters (values of 12 characters or fewer are fully masked), and probe
  curls use `$NINE_ROUTER_API_KEY` when no key exists.

## Verdict classification (first match wins)

| # | Code | Trigger | Retried | Disables model |
|---|------|---------|---------|----------------|
| 1 | `timeout` | message names a timeout / abort | yes | no |
| 2 | `network` | DNS/socket/connect failure | yes | no |
| 3 | `auth` | 401/403 or "invalid api key" | no | no |
| 4 | `billing` | credits, quota, plan, free tier | no | no |
| 5 | `not_configured` | no credentials / no connection | no | no |
| 6 | `rate_limited` | 429 | no | no |
| 7 | `deprecated` | 404 naming the model | no | no |
| 8 | `not_found` | any other 404 | no | no |
| 9 | `probe_mismatch` | 400/422 naming a request parameter | no | no |
| 10 | `not_applicable` | route/kind/audio unsupported | no | no |
| 11 | `provider` | other HTTP error | yes | yes |
| 12 | `unknown` | anything else | yes | yes |

`auth`/`billing` also short-circuit the rest of that provider in the same run
(`skippedByReason.deadProvider`), so a dead provider is probed once, not once
per model. `NEVER_DISABLE_CODES` = `timeout`, `rate_limited`, `network`,
`not_configured`, `not_applicable`, `auth`, `billing`, `probe_mismatch`.

## Readiness precedence (`buildReadiness`)

`blocked → disabled → all connections auth/billing-unavailable → cooldown →
(noAuth + notice + zero connections) needs_key → credentialed + zero
connections needs_connection → hidden → ready`.

A provider whose anonymous tier is blocked upstream is reported as
`needs_key` with a link to obtain a key, instead of the old misleading
"No connections" state.

## Endpoints added

| Endpoint | Purpose |
|----------|---------|
| `GET /api/models/metadata?ids=a/b,c/d` | bulk `{ value, source, fetchedAt }` records + compact per-field sources |
| `GET /api/models/capabilities?ids=a/b` | per-capability `true/false/null` + note + checked time |
| `POST /api/models/capabilities/probe` | bounded capability probe (≤25 models × 5 capabilities) |
| `POST /api/models/metadata/refresh` | bounded catalog refresh; reports `enabled:false` when `MODEL_CATALOG_ENRICH=off` |
| `GET /api/models/compatibility?fullModel=a/b&kind=…` | one model's metadata, readiness, connections (masked), locks, last probe, usage, masked curl |

All host-derived URLs (curl examples) use `req.protocol` + `req.get("host")`;
neither `20128` nor `3001` appears anywhere in source.

## Automated tests added

| File | Proves |
|------|--------|
| `model-metadata.test.js` | provenance precedence, equal-source refresh, capability merge/no-downgrade, unknown-source rejection, persistence/bulk/sources, `getModelInfo` unknown context = `null`, `MODEL_INFO` never seeds a context window |
| `model-catalog.test.js` | exact + version-suffix matching only (no gpt-4↔gpt-4o), normalization, `MODEL_CATALOG_ENRICH=off` makes **zero** fetches and writes nothing, catalog writes carry `source:"catalog"` and normalized pricing, provider values not overwritten, cached fallback on throw/HTTP 500, malformed JSON writes nothing |
| `model-compatibility.test.js` | nine readiness cases (blocked, disabled, auth, billing, cooldown, noAuth→needs_key, no connection, hidden, ready), lock filtering, secret masking, host-derived masked curl, correct route per kind, `max_tokens:32`, `temperature:0`, no hardcoded ports |
| `model-capability-probes.test.js` | per-capability request shapes, evidence only from a real answer (tool call, JSON, vision text, reasoning content/budget, parsed stream chunk), failures stay `null`, probe-verified capabilities skipped on rerun, non-probe values refreshed, 125-call cap |
| `model-verdicts.test.js` | the 12-row table, retriable set, never-disable set, dead-provider short-circuit (4 models, 1 call), billing does not skip another provider |
| `model-kind-resolution.test.js` | 27 ids across 7 kinds, explicit `type` → provider config lists → single `serviceKind` → keywords → chat, alias normalization |
| `frontend/test/model-kind-parity.test.js` | client `classifyModelCategory` equals server `resolveModelKind` for the same 27 ids and precedence cases |

## Manual checks on a live router (not run in this offline environment)

These require at least one real connection and are the remaining
human-verifiable steps. Unless stated otherwise, values in the UI must show a
source badge and `unknown` for missing data.

1. **Provenance.** Open Models → a model → Compatibility. Every stat card
   (context, max output, pricing, modalities) shows a source badge. A model
   with no data shows `unknown`, not `200k` or `$0`.
2. **Catalog off switch.** Start with `MODEL_CATALOG_ENRICH=off`, press
   *Refresh metadata*. The response shows `enabled:false`, `enriched:0`, and
   the process makes no outbound catalog request.
3. **Catalog fail-soft.** With enrichment on, block the catalog host (or work
   offline) and refresh. The request must not throw; previously cached values
   stay, and the source row reports the cached/error state.
4. **Readiness matrix.** Check one model per state: blocked, disabled,
   auth-failing connection (`needs_connection`), billing-failing account,
   rate-limited (`cooldown` with countdown), noAuth provider with a blocked
   anonymous tier (`needs_key` + key link), hidden, ready.
5. **Capability probes.** Press *Probe capabilities* on a chat model. The
   table must show Verified / Unsupported / Not verified distinctly, with the
   evidence note and checked time. Rerunning must not downgrade a
   previously verified capability.
6. **Masked curl.** The curl shown for a model with a key contains only the
   first 6 and last 4 characters; with no key it contains
   `$NINE_ROUTER_API_KEY`. Copying it must not leak the key.
7. **Verdicts.** Run a batch that includes a model with a broken key and one
   with a good key. The broken row must read NEEDS KEY (amber), not a red
   model failure, and the good row must still pass. A single dead provider
   must be probed once and its siblings reported as skipped.
8. **Kind parity.** For each media page (image, TTS, STT, embedding, video,
   search) the model appears under the same kind in the grid, the test batch
   and the compatibility modal.

## What was deliberately not done

- No value is fabricated: no default context window, no assumed pricing, no
  capability inferred from an id alone beyond the documented kind keywords.
- No paid API call or network request is made by the test suite.
- No new npm dependency, no manual metadata entry UI.
- Auto-test scheduler, manual batch bar and model grid layout were kept.
