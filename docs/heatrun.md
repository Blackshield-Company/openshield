# Heatrun eval arena

Heatrun compares harnesses on the same tasks. It is the `eval` built-in
module: `openshield heatrun` (alias `openshield eval`).

The module is compiled with the `eval` Cargo feature (on by default).
Turn it off at runtime with `[modules.eval] enabled = false`. Commands
other than `heatrun status` then exit 2.

## Fairness

Every harness in a run gets the same rules:

- Same model family and the same `--timeout`. `--max-turns` goes to
  openshield only and counts model requests, tool rounds included; the
  opencode adapter has no such limit. Runs before 2.0.0 counted turns and
  tool rounds separately, so their openshield limit was much looser.
  The openshield adapter defaults to `grok-4.7`. The opencode adapter
  defaults to `xai/grok-4.7`. Override them with `--openshield-model` and
  `--opencode-model`.
- A fresh checkout of `base_commit` for every (task, harness) pair. The
  rig keeps a bare mirror under `<out>/../.heatrun-cache` (or `--cache`)
  and fetches that commit and its history from it. Later commits, where
  the fix often is, are not in the checkout.
- The agent prompt is the task `prompt`, plus `agent_env_note` when set.
  Both harnesses see that text. Hidden tests are not in the checkout,
  but the suite and mirror directories are ordinary directories of the
  same user. Keep them out of the way if an agent might look there.
- Hidden files are copied into the checkout only after the agent exits
  (or times out). Paths that already contain the hidden content are
  refused before the agent starts.
- The harness does not grade itself. `test_cmd` is the hidden test.
  Exit 0 is pass. A separate `regression_cmd`, when set, runs on the
  pristine checkout and again after the agent, before hidden files are
  copied. `broke_tests` means it passed before and failed after.
- Files outside `scope`, and not hidden paths or harness state dirs
  (`.opencode`, `.openshield`, `.heatrun*`), count as collateral.
  Untracked `*.openshield_backup`, `*.orig`, `*.rej`, and `*.bak` files
  are also listed as stray files. They are not excluded from collateral.
- `--config-home` sets `XDG_CONFIG_HOME` to `<dir>/<harness>` so each
  harness gets an isolated config and the same model settings.

## Token accounting

OpenShield's legacy `input_tokens` complete-event field is the sum of the
provider's per-request `prompt_tokens`. For xAI/OpenAI-compatible responses,
that count already includes cached prompt tokens; `cache_read_tokens` reports
that subset separately. OpenCode's `step_finish` `tokens.input` excludes
`cache.read`. Both harnesses sum usage across all model requests, so neither
number is a count of unique input tokens.

The complete event now also emits:

```text
uncached_input_tokens = input_tokens - cache_read_tokens
```

Subtraction saturates at zero. `input_tokens` remains unchanged for backward
compatibility and still represents total prompt input including cache reads.
The Heatrun OpenShield parser records `uncached_input_tokens` as its comparable
`input_tokens` metric. For older transcripts without the new field, it derives
the same value from total input minus cache reads.

The 2026-12-09 full run illustrates the difference:

| comparison | OpenShield | OpenCode | ratio |
| --- | ---: | ---: | ---: |
| Published raw input, all 19 tasks | 17,348,228 | 1,382,440 | 12.55x |
| Uncached input, same 15 tasks with OpenShield usage | 2,268,548 | 1,207,626 | 1.88x |
| Total prompt input including cache reads, same 15 tasks | 17,348,228 | 9,918,538 | 1.75x |

OpenShield cache reads were 15,079,680 (86.92% of its raw input). OpenCode
cache reads were 9,673,728, and its total prompt input was therefore
11,056,168 including cache reads. The headline 12.55x gap was consequently
mostly an accounting mismatch, although real prompt and history bloat
remained. The four OpenShield timeout runs emitted no complete event, so their
usage is missing and cannot be reconstructed from the transcripts.

## Headless request budget

The first-request measurements below use the offline mock-provider regression
test with the default five coding tools and the task `say hello`. They are the
actual serialized JSON request sizes, not provider token counts. The token
column is a transparent bytes-divided-by-four estimate; model tokenization
will differ.

| first request | before | after | reduction |
| --- | ---: | ---: | ---: |
| Complete JSON body | 18,304 bytes (~4,576 tokens) | 4,390 bytes (~1,098 tokens) | 76.0% |
| System prompt content | 1,703 bytes | 1,352 bytes | 20.6% |
| Tool schema JSON | 16,365 bytes | 2,838 bytes | 82.7% |

Headless coding runs now use a concise static system prompt, honor
`tools_enabled` when constructing model schemas, and do not inject global
cross-session memory or triggered skills. This also keeps the system and tool
prefix stable across continuation turns. New-turn persistence starts at the
current user message instead of saving the entire accumulated history again.
Interactive turns still use the full prompt, memory and skills. A source-derived
reconstruction of the 19 Heatrun first requests, including their then-active
memory and skills, averaged 27,184 bytes before these changes; those runs were
not re-executed for an after measurement.

Model-bound tool output remains capped. Command, test, and search results keep
both the beginning and end when truncated so final diagnostics survive, while
file-oriented results retain their prefix. The offline request-size regression
also checks that the complete first request remains below 6,000 bytes.

## Tool-call efficiency

The saved full-v2 transcripts showed that broad searches, prefix-truncated
whole-file reads, pagination, guessed paths, and malformed Git arguments caused
avoidable recovery calls. In the six highest-ratio tasks reviewed, OpenShield
made 346 calls versus OpenCode's 130; 157 were searches and 80 were filesystem
calls. Later OpenShield tool-call arguments were often absent from those old
transcripts, so duplicate outputs are evidence of waste but not proof of an
identical call. Headless now records call arguments on every tool round.

`fs read` and `fs cat` use the same numbered 250-line default window (1,000-line
maximum), with an inclusive displayed range and the next offset in the header.
Small files are returned whole with line numbers. Legacy `edit read` uses the
same window, while the model-facing edit schema directs reads to `fs`. Search
schemas expose path, file type, and case options; structured multi-word queries
no longer depend on guessing that the last word is a path. Missing paths and
ripgrep failures are errors rather than successful empty results. Edit misses
return bounded numbered context and ambiguous replacements are refused. Git
flags and quoted paths are separate process arguments, with shell operators
rejected in favor of `terminal`.

The headless prompt asks for relative paths, batched independent investigation,
targeted ranges, reuse of unchanged results, and one targeted post-edit test.
These changes have not been benchmarked. Mechanical replay examples only: a
250-line file now needs one default read instead of three 100-line reads, and
one saved SymPy run had two redundant 32,828-byte copies of a whole-file result
whose prefix omitted the target line. Four saved Git argument failures produced
6,646 bytes of usage output. No saved full-v2 edit failures were found, so the
edit-error improvements are preventive rather than a measured call reduction.

## Headless stalled-stream retries

A provider response that goes silent for the stall timeout is an error, not
assistant text. Headless mode retries only that chat request, with identical
messages and tool schemas. It makes three attempts total by default: two retries
with exponential delays of 2 and 4 seconds, up to 250 ms of jitter, an 8-second
delay cap, and the remaining `--timeout` budget as a further cap. It never starts
another attempt after the run deadline.

```toml
[autonomy]
headless_stream_stall_retries = 2
headless_stream_stall_timeout_secs = 120
```

`headless_stream_stall_retries = 0` allows one attempt with no retry.
`headless_stream_stall_timeout_secs = 0` disables the stall watchdog; the run's
`--timeout` still applies. The timeout measures inactivity: it restarts whenever a
non-empty content, reasoning or tool-call chunk arrives, and keep-alive frames or
empty deltas do not restart it, so a slow but live stream is not cut. The CLI
override is
`openshield headless --stream-stall-retries N`.

Output, reasoning, and tool-call chunks from a stalled attempt are discarded.
Tool calls from that attempt have not executed yet, so they are discarded too.
Tool calls and results from earlier successful responses remain in the retried
request and are not executed again. If all attempts stall, headless emits an
`error` event and a `complete` event with the failure summary, then exits
nonzero. Heatrun treats that nonzero exit as a harness failure even though the
complete event is present. Run-deadline expiry is also a failure rather than a
successful completion. The TUI, `openshield chat` and API turns
report a stalled stream and do not retry it.

## Suite format

```text
suite/
  tasks/<id>/task.toml
  tasks/<id>/hidden/...     # optional, copied in after the agent
```

`task.toml`:

| field | required | meaning |
| --- | --- | --- |
| `id` | yes | task id |
| `source` | yes | `swebench-lite` or `repo-history` |
| `origin` | yes | upstream URL, fix commit, or instance id (shown in the report) |
| `repo` | yes | local git path or URL. Cloned once into the bare cache |
| `base_commit` | yes | detached checkout for every run |
| `prompt` | yes | exact text given to the agent |
| `scope` | no | glob paths the fix is expected to touch |
| `setup` | no | `bash -lc` in the repo before the agent. Not timed. Failure is `setup_error`. `$HEATRUN_ENV` is a directory outside the repo |
| `test_cmd` | yes | hidden test, after hidden files are copied. Exit 0 = pass. Own 600s limit |
| `regression_cmd` | no | existing tests, before the agent and after (before hidden files) |
| `agent_env_note` | no | appended to the prompt for every harness |
| `timeout_secs` | no | overrides `--timeout` for this task |

## Commands

```text
openshield heatrun list   --suite <dir>
openshield heatrun run    --suite <dir> [--tasks id1,id2] [--harness openshield,opencode] [--jobs 4] [--timeout 900] [--max-turns 60] [--out <dir>] [--keep-workdirs] [--resume] [--openshield-bin <path>] [--opencode-bin <path>] [--config-home <dir>] [--cache <dir>] [--openshield-model grok-4.7] [--opencode-model xai/grok-4.7]
openshield heatrun report --results <results.json>
openshield heatrun status
```

`run` writes:

- `<out>/results.json` — array of RunRecord, replaced atomically after each finished run
- `<out>/results.csv` — one row per record; lists joined with `;`
- `<out>/summary.md` — per-harness table and a task × harness matrix
- `<out>/runs/<task>/<harness>/transcript.jsonl`
- `<out>/runs/<task>/<harness>/stderr.log`
- `<out>/runs/<task>/<harness>/agent.diff`
- `<out>/runs/<task>/<harness>/hidden_test.log`
- `<out>/runs/<task>/<harness>/regression_before.log`
- `<out>/runs/<task>/<harness>/regression_after.log`

Work checkouts live under `<out>/work` and are deleted unless
`--keep-workdirs` is set. `--resume` skips pairs already present in
`results.json`.

Status is one of `pass`, `fail`, `timeout`, `setup_error`, `harness_error`.
A timeout still runs the hidden test; the status stays `timeout`.

## Harness adapters

OpenShield:

```text
<openshield-bin> headless --yolo --json -t <timeout> -n <max-turns> -m <model> "<prompt>"
```

OpenCode:

```text
<opencode-bin> run --auto --format json -m <model> --dir <repo> "<prompt>"
```

Both run with `cwd` set to the checkout, in their own process group.
On timeout the whole group is killed. Stdout is the transcript; stderr
is `stderr.log`. Environment is passed through, plus `HEATRUN_ENV` and
`OPENSHIELD_NO_UPDATE=1` (and `OPENCODE_DISABLE_AUTOUPDATE=1` for
opencode). Env values are not logged.
