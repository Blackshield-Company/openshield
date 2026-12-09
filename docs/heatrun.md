# Heatrun eval arena

Heatrun compares harnesses on the same tasks. It is the `eval` built-in
module: `openshield heatrun` (alias `openshield eval`).

The module is compiled with the `eval` Cargo feature (on by default).
Turn it off at runtime with `[modules.eval] enabled = false`. Commands
other than `heatrun status` then exit 2.

## Fairness

Every harness in a run gets the same rules:

- Same model family and the same limits (`--timeout`, `--max-turns`).
  The openshield adapter defaults to `grok-4.7`. The opencode adapter
  defaults to `xai/grok-4.7`. Override them with `--openshield-model` and
  `--opencode-model`.
- A fresh checkout of `base_commit` for every (task, harness) pair. The
  rig keeps a bare mirror under `<out>/../.heatrun-cache` (or `--cache`)
  and clones with `git clone --shared`.
- The agent prompt is the task `prompt`, plus `agent_env_note` when set.
  Both harnesses see that text. They do not see hidden tests.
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
