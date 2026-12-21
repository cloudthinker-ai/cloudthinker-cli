---
name: cloudthinker-review
description: 'Use before opening a pull request, or when asked to review local changes with CloudThinker: runs cloudthinker review, confirms each finding in the code, fixes the confirmed ones, and reports what was found, fixed, and dismissed.'
---

# Review local changes or inspect a tracked review

## Review and fix before a pull request

1. Run `cloudthinker review --base <target branch> --json`, for example `--base origin/main`.
2. Read each finding at its `file` and `line`, with the code around it. Confirm the defect is real
   before you act on it.
3. Fix each confirmed finding with the smallest change that removes the defect.
4. Run the same review once more to check the fixes.
5. Report what the review found, what you fixed, and what you dismissed, with one reason for each
   dismissal.

A failed run (any exit code other than 0 or 6) is not a clean result. Report the error; never claim
the change is clean. The findings are sent to CloudThinker so the first review of the pull request
can credit them; add `--no-upload` to keep them on this machine.

## Prepare a Worker for Loupe

```bash
cloudthinker review setup --worker '<worker-name-or-id>'
cloudthinker review doctor --worker '<worker-id>'
cloudthinker review doctor --worker '<worker-id>' --connection '<connection-id>' \
  --provider gitlab --repository 'group/project' --json
```

`setup` starts or resumes a cloud conversation bound to the selected shared Worker.
Open the printed web link to follow the agent and answer questions. When only one
shared Worker is available, `setup` can select it without `--worker`. The agent
investigates the checkout and asks before installing tools.

`doctor` checks Worker prerequisites in the current workspace. Without a repository
scope, it does not verify app startup, sign-in, or a browser journey. Supply all four
scope flags to include saved setup observations for that exact repository and Worker.
Those observations describe the machine and checkout used for the earlier check;
doctor does not rerun the journey. Report the observed state, activation, and any
missing evidence. Exit 0 requires passing prerequisites and a current, enabled full
observation; other states exit 1.

## Review the current worktree locally

```bash
cloudthinker review
cloudthinker review --base origin/develop --json
```

Bare `review` checks staged, unstaged, and non-ignored untracked changes against `HEAD`. `--base`
checks from the merge base with that ref and includes dirty edits. This path requires CloudThinker
login and starts the bundled Pi agent in the local checkout with read-only `read`, `grep`, `find`,
and `ls` tools. CloudThinker supplies model inference, so requests and responses pass through its normal gateway observability. Local Pi entries and findings are not mirrored as Agent CLI session entries or saved chat messages. Findings are validated and printed by the CLI. It does not create
a source-control review, post comments, edit files, or change the Git index.
When the `origin` remote is a repository connected to CloudThinker, the review uses that
repository's review instructions and Learnings, and the findings are sent to CloudThinker so the
first review of the pull request for this branch credits them (`uploaded` in `--json`).
`--no-upload` keeps them local. A diff over 40 KiB is reviewed in parts, and `--timeout` limits the
whole review. Findings that do not point at a changed line are dropped and counted in
`dropped_findings`. A clean result means
the model returned no findings; it is not a guarantee that the change is defect-free.

When the scope is empty, the base cannot resolve, authentication fails, CloudThinker is unavailable,
or the model response is invalid, report the error as a failed review. Do not turn an incomplete
review into a clean result. A timeout stops the local agent; rerun the review to try again.

`--fail-on <low|medium|high|critical>` exits 6 when a finding has that severity or a worse one. Use it when the task gates on the review; the findings still print first.

## Inspect a tracked review

Read this module when checking review progress or findings for a merge request or pull request. Establish the intended identity using the auth module before the first authenticated command.

Run `cloudthinker review status <MR_URL> --json` to see up to 20 attempts, their phase times, and recorded retry bookings.

## Read status and findings

```bash
cloudthinker review status '<mr-or-pr-url>' --json
cloudthinker review findings '<mr-or-pr-url>' --json
cloudthinker review findings <finding-id>        # one finding, JSON
```

Use the exact provider URL from the task. Add the selected global `--workspace` and `--url` before `review` when applicable. These commands inspect an already tracked CloudThinker review. They do not trigger a review, submit fixes, resolve findings, approve, or merge the provider request.

Read the returned status, verdict, severity counts, and findings. Exit 0 means the lookup succeeded; it does not mean the review passed or has no findings. Report the actual review result and any incomplete coverage.

## Read Review Issues

```bash
cloudthinker review issues list --state open --severity high
cloudthinker review issues list --kind pipeline --all
cloudthinker review issues get <issue-id>
```

Review keeps each problem it finds as an Issue: a finding on a change, a failed pipeline, or a pattern across a repository. `list` shows the workspace's Review Issues, most severe first; `--state` is `open` (the default), `closed` or `all`. `get` returns one Issue with its write-up in `body`. A finding's ID is also its Issue ID, so `review issues get <finding-id>` works too. Prefer these over `review findings <finding-id>`, which reads the older finding record and is deprecated.

## Wait for the review

```bash
cloudthinker review watch '<mr-or-pr-url>' --timeout 60 --json
```

A client timeout stops waiting without stopping the review. Recheck the same URL. `watch --fail-on <severity>` exits 6 when the finished review has a finding at that severity or worse; a failed review exits 1. If the review is unknown, verify the URL and workspace; do not invent a trigger command or claim there are zero findings.

For authentication errors, read the auth module. For unsupported operations, state the limitation and use another authorized workflow only when the task calls for it.
