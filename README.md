<div align="center">

<h1><img src=".github/logo.svg" alt="" width="48" height="48" align="absmiddle"> FerrFleet Runner</h1>

**The open source process that executes one FerrFleet agent run.**

Runs next to your repository and on your own Claude credential. FerrFleet itself, the control plane, is a hosted service.

[![Latest release](https://img.shields.io/github/v/release/FerrLabs/FerrFleet-Runner)](https://github.com/FerrLabs/FerrFleet-Runner/releases/latest)
[![CI](https://github.com/FerrLabs/FerrFleet-Runner/actions/workflows/ci.yml/badge.svg)](https://github.com/FerrLabs/FerrFleet-Runner/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/FerrLabs/FerrFleet-Runner)](LICENSE)

[FerrLabs](https://ferrlabs.com) | [Releases](https://github.com/FerrLabs/FerrFleet-Runner/releases)

</div>

The process that executes one FerrFleet agent run. It is what
`ghcr.io/ferrlabs/ferrfleet/runner` contains, and it is here in the open because
you are being asked to run it next to your repository and your Claude
credential. "Trust the binary" is not an answer to that.

FerrFleet itself, the control plane that schedules runs and stores their
transcripts, is a hosted service and is not in this repository.

## What it does

Given a run id and a token, it asks the API for the run's configuration, clones
the repository if the run has one, starts the `claude` CLI with the composed
prompt, streams the events back as they happen, and reports the result.

Besides the persisted events (messages, thinking, tool calls, usage), the runner
starts `claude` with `--include-partial-messages` and forwards the model's
partial text and thinking as `delta` events. Deltas are coalesced to at most one
request per kind every 150 ms, flushed before the complete message they belong
to, sent once with a 2 s timeout and dropped on any failure (an API that does
not know them answers `422`). At most 4 are queued behind a slow API, the rest
are dropped. They never retry and never fail the run.

The prompt is split so it caches across runs. When the configuration carries a
`stable_prefix` that `prompt` starts with, that prefix (the agent's own
instructions, the same on every run of the agent) goes into the system prompt
through `--append-system-prompt-file`, and only the rest of `prompt` (the event
context, the diff, the repository context) is the `-p` turn, written to the
CLI's stdin. Neither goes through `argv`, whose per-argument cap (128 KiB on
Linux) a large pull request would exceed. The environment note
appended after it holds no per-run value, and `--exclude-dynamic-system-prompt-sections`
keeps the auto memory path, which follows the working directory, out of the
system prompt. Two runs of the same agent therefore send a byte-identical system
prompt, and the second one reads it from the prompt cache. Without a
`stable_prefix`, or when `prompt` does not start with it, the whole `prompt` is
the `-p` turn, as before.

Everything it needs arrives at startup:

| Variable | Required | What |
| --- | --- | --- |
| `FERRFLEET_API_URL` | yes | Base URL of the API. Routes sit at its root. |
| `FERRFLEET_RUN_ID` | yes | The run to execute. |
| `FERRFLEET_RUN_TOKEN` | yes | Scoped to that one run, and expiring with it. |
| `CLAUDE_CODE_OAUTH_TOKEN` | yes | Yours. Without it the agent starts and does nothing. |
| `CLAUDE_ENV_FILE` | no | A KEY=VALUE credentials file loaded into the environment of `claude`. Defaults to `/vault/secrets/claude.env`; our own deployments inject the token above instead. |

It holds no credential of its own. The GitHub token it pushes with is minted
per run by the API, scoped to that run's repository, and fetched at the moment
it is needed; the private key that mints it never leaves the API.

### How the agent's commits are published

The agent commits locally, then runs `ferrfleet-runner push`. The runner
recreates each local commit on the run's branch with GitHub's
`createCommitOnBranch` mutation, so GitHub signs it and reports it as verified,
with no signing key anywhere. This satisfies a ruleset that requires signed
commits. The token stays out of the agent's hands, as for a clone.

- The author is the owner of the token: the FerrFleet app, or the user behind the
  GitHub connector when the agent pushes with it. The local `user.name` and
  `user.email` are not used. The committer is GitHub.
- The repository and branch are the ones in the run's configuration. The command
  takes no argument.
- A branch that does not exist yet is created at the commit the work started
  from. A pull request branch that was deleted is not recreated.
- A branch that moved is never overwritten. The command fails and says to fetch,
  rebase and run it again.
- Pushed commits cannot be rewritten: a rebase, amend or reset of them is
  refused. Commits that are already on another branch are not copied.
- The token needs `contents: write`.
- GitHub cannot express merge commits, symlinks, submodules or file mode changes
  (`chmod +x`, new executable files) this way. Such a commit is refused before
  anything is sent. Editing an executable file keeps its mode.

`git push` still works with the run's credentials, but its commits are unsigned.
The agent is told to use `ferrfleet-runner push`.

### What is redacted, and what is not

The agent can print anything it can read, so every event is redacted before it
leaves the runner, and so is every log line it writes.

Replaced by `<redacted>` wherever they appear, inside longer words too:

- The exact value of every environment variable of the runner whose name has a
  credential word in it (`TOKEN`, `KEY`, `SECRET`, `PASSWORD`, `AUTH`,
  `CREDENTIAL`, `COOKIE`, ...): `FERRFLEET_RUN_TOKEN`, `FERRFLEET_POOL_TOKEN`,
  `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`, `GH_TOKEN` and the like, the
  same names in `CLAUDE_ENV_FILE`, the run token of a leased run, and the
  connector credentials in the run's MCP configuration (header values, and env
  values with a credential name).
- GitHub token shapes (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`),
  a password in URL userinfo, and the value of an `Authorization:` or
  `Proxy-Authorization:` header line, as printed by `GIT_CURL_VERBOSE` or
  `curl -v`.
- In error events and logs only: the word after `Bearer` or `Basic`. Agent
  messages, thinking and tool output keep those words as they are.

Limits:

- A value shorter than 8 characters is not registered, and the runner logs the
  variable name when it skips one.
- A registered value is replaced even inside an unrelated word or URL.
- A secret the runner never sees is caught only by its shape: the installation
  token the agent fetches through `GIT_ASKPASS` is, because of its `ghs_`
  prefix; an unprefixed credential the agent reads from a file is not.
- Live deltas are redacted per 150 ms batch. A secret split across two batches
  shows in two halves on a live viewer. Deltas are not stored, and the final
  message that is stored is redacted whole.
- A line that contains `Authorization:` is treated as a header line, so the
  rest of it is replaced even in prose.
- Secrets in MCP server arguments or URLs are not registered.

## Using it from GitHub Actions

The action in this repository does both halves: it creates the run against the
API and executes it here.

```yaml
name: review
on: pull_request

jobs:
  ferrfleet:
    runs-on: ubuntu-latest
    steps:
      - uses: FerrLabs/FerrFleet-Runner@v1
        with:
          agent: pr-agent
          token: ${{ secrets.FERRFLEET_ORG_TOKEN }}
          claude-token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}
```

`token` must be a FerrFleet **organization** token carrying the `agents:run`
scope. A personal token resolves to a human and is stripped of its org before it
reaches an org-scoped route, so it cannot create a run at all.

The agent must be set to an external runner in FerrFleet. If it is not, the API
answers `409` and the action says so rather than failing obscurely: FerrFleet
runs that agent itself, and a second run started here would be a duplicate.

Outputs are `run-id` and `url`, set as soon as the run exists, so a later step
can comment the link on the pull request even when the run itself failed.

### Dispatching with a pool token

`token` also accepts a runner pool token (`ffrp_...`). The mode is chosen by the
prefix: an `ffrp_` token dispatches, anything else is an organization token and
behaves as above. A pool token only reaches the agents of its own pool, so it is
a smaller secret to put in a repository than an organization token.

```yaml
      - uses: FerrLabs/FerrFleet-Runner@v1
        with:
          agent: pr-agent
          token: ${{ secrets.FERRFLEET_POOL_TOKEN }}
          claude-token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}
```

The runner calls `POST /runner-pools/dispatch` with the agent and the event
context, receives a run id and run token, and executes that run as a leased one:
claim, configuration, clone, `claude`, events, result. The step exits with the
run's status. The pool token is removed from the environment of `claude`, `git`
and everything the agent starts. A `400`, `401`, `404` or `409` from the API
fails the step at once with the message it sent. Connection errors, `429` and
`503` are retried with a capped exponential backoff for up to 10 minutes, so a
FerrFleet restart does not lose the run. When the context carries a `head_sha`,
other `5xx` answers and timeouts are retried too: if the first request did reach
the API, the retry gets a `409` (a run for that commit is already in flight) and
the step fails with that message instead of starting a second run. Without
`head_sha` those ambiguous failures are not retried.
`run-id` and `url` are set once the run exists.

The same thing from a shell: `ferrfleet-runner dispatch <agent-id> '<context-json>'`
with `FERRFLEET_API_URL` and `FERRFLEET_POOL_TOKEN` set.

### Runners without a Docker daemon

The default runs the published image, which needs a daemon. A hardened
self-hosted runner usually has none: a non-privileged Kubernetes pod has no
socket and no `dind` sidecar, and granting it one means granting root on the
node. `mode: binary` downloads the release binary for the runner's architecture
and executes it directly.

```yaml
      - uses: FerrLabs/FerrFleet-Runner@v1
        with:
          mode: binary
          agent: pr-agent
          token: ${{ secrets.FERRFLEET_ORG_TOKEN }}
          claude-token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}
```

What the runner has to provide: Linux on x86_64 or aarch64, and `curl`, `git`,
`jq`, `tar` and `sha256sum` on PATH. The step checks all of that before the run
is created, so a missing tool fails the job rather than leaving a claimed run
with nothing executing it. `python3` is only warned about, because agent prompts
are told it is there.

The Claude CLI is installed into `~/.local/bin` unless `claude` is already on
PATH, in which case yours is used as it is. It defaults to an exact version that
Renovate bumps; override it with `claude-cli-version` if
you want a different one on a runner that has none.

Both downloads are cached with `actions/cache`: the runner binary per release
and target, the Claude CLI per version. A cache hit skips the download, so only
the first run after a release or a CLI bump pays for it. The runner archive is
checked against a freshly downloaded `checksums.txt` on every run, cached or not.
Only an exact `claude-cli-version` is cached; a channel such as `stable` downloads
every time. The CLI's autoupdater
is disabled (`DISABLE_AUTOUPDATER=1`, also set in the image), so a run uses the
pinned version and never downloads an update at start.

The runner needs Claude Code 2.1.98 or newer, the release that added
`--exclude-dynamic-system-prompt-sections`. It runs `claude --version` before
starting the agent and fails the run with a message naming both versions if the
CLI on PATH is older.

`version` picks the release: a bare major such as `1` takes the newest release
of that major, matching what `image: ...runner:1` does, and a full `1.2.3` takes
that one exactly.

The agent runs in a fresh `$RUNNER_TEMP/ferrfleet-workdir-XXXXXX` rather than the
`/workdir` of the image, and Claude Code tells it which directory it is in. The run looks
identical from FerrFleet's side.

What does differ, and it is the thing to weigh: the container was the isolation
boundary, and binary mode removes it. An agent runs under `bypassPermissions`,
so in docker mode "only the working directory is writable" is enforced by the
container, while here the same sentence in the system prompt is advice. The
agent has the job's workspace, `$HOME`, and whatever else that runner holds, and
a self-hosted runner usually holds more than a hosted one. The org token is kept
out of its environment deliberately, and the run token it does get dies with the
run, but nothing stops the agent reading the rest of the machine.

So the choice is not "hardened runner, therefore binary mode". It is a daemon on
the runner, or an agent with the run of it. If both are unacceptable, a
throwaway hosted runner in docker mode is the third option.

### What makes the step fail

The run failing: a non-zero exit from the agent, a refusal from the API, a run
that came back queued rather than started.

Not the agent's findings. A finished run reports `status` and `exit_code` and
nothing structured about what it concluded, so a step that failed on "the
reviewer found something" would have to pattern-match the transcript. That is
the kind of check that passes for months and then quietly stops matching. If you
want FerrFleet to gate a merge today, read `run-id` in a later step and decide
there.

### Running it without the action

```bash
docker run --rm \
  -e FERRFLEET_API_URL -e FERRFLEET_RUN_ID -e FERRFLEET_RUN_TOKEN \
  -e CLAUDE_CODE_OAUTH_TOKEN \
  ghcr.io/ferrlabs/ferrfleet/runner:1
```

Or without a container at all, on any Linux host:

```bash
FERRFLEET_WORKING_DIR=/tmp/ferrfleet-workdir ferrfleet-runner
```

Creating the run first is one HTTP call, covered in
[the external runners guide][guide]. Nothing about this is GitHub-specific:
any CI that can make a request and run a container, or just a binary, works the
same way.

`FERRFLEET_WORKING_DIR` overrides the working directory the API asks for, which
is the `/workdir` of the image. Set it anywhere you can write. It is also what
the agent is told its working directory is, so the two cannot drift apart.

## Two runners on one run

A re-run of a workflow, a retried job, or two workflows watching the same event
can each produce a runner for the same run id. The runner claims the run before
doing anything, and the loser exits having touched nothing. The decision is made
by the API in one conditional statement, because runners cannot see each other.

You do not have to design around it and you cannot switch it off.

## Taking runs from a pool

The modes above execute a run somebody already created. `ferrfleet-runner agent`
works the other way round: it is a long-lived process on a machine you host,
registered to one of your organization's runner pools, that asks FerrFleet for
the next run of an agent pointed at that pool, executes it, and asks again. Every
call goes out from the runner, so it works behind a firewall that only allows
outbound HTTPS. Pools themselves are created in FerrFleet, which hands you the
pool token once.

| Variable | Required | What |
| --- | --- | --- |
| `FERRFLEET_API_URL` | yes | Base URL of the API. |
| `FERRFLEET_POOL_TOKEN` | yes | The pool's `ffrp_...` token. It only opens the lease route. |
| `FERRFLEET_RUNNER_NAME` | no | Label shown on the run page. Defaults to the hostname. |
| `FERRFLEET_WORKING_DIR` | no | Where runs work. Defaults to `ferrfleet-runs` in the temp directory. |
| `ANTHROPIC_API_KEY` | yes | Yours, read by `claude` from this process's environment. |

```bash
docker run -d --restart unless-stopped \
  -e FERRFLEET_API_URL=https://api.ferrfleet.com \
  -e FERRFLEET_POOL_TOKEN -e FERRFLEET_RUNNER_NAME=build-farm-07 \
  -e ANTHROPIC_API_KEY \
  ghcr.io/ferrlabs/ferrfleet/runner:1 agent
```

Use an Anthropic API key from a workspace you set aside for these runs, so its
spend and its rate limits are visible on their own. The Claude credential stays
on your machine: the runner never sends it to FerrFleet, and FerrFleet never asks
for it.

What happens to each run:

1. The runner long-polls `POST /runner-pools/lease` with the pool token. An empty
   answer is followed by the next poll at once; a `429`, a `5xx` or an
   unreachable API by a pause that doubles up to 30 seconds. A `401` means the
   token is wrong, was rotated or its pool was revoked, and the process exits
   with an error saying so.
2. A lease brings a run id and a run token. From there the run goes exactly as an
   external one: claim, configuration, clone, `claude`, events, result. The pool
   token is not used again for that run, and is removed from the environment of
   `claude`, `git` and everything the agent starts.
3. From the lease until the run ends, the runner heartbeats with the run token at
   the interval FerrFleet asks for. Each heartbeat carries a `resources` object
   when the container's cgroup (v2, or v1) is readable: the CPU and memory
   capacity (the cgroup limit, else the host total), and the average and peak
   CPU (millicores) and memory (bytes) of the whole container, sampled every 5
   seconds since the run started. The field is left out when no cgroup is
   readable.
4. When FerrFleet takes the run back (a `410` on the heartbeat because it was
   cancelled or superseded, or a `409` on any route because this runner lost the
   lease), the runner kills `claude`, reports nothing more for that run, and goes
   back to polling.
5. `claude` runs in its own process group, and the runner marks itself a child
   subreaper (`PR_SET_CHILD_SUBREAPER`) so that a process which loses its parent
   is adopted by the runner instead of by init. When the run ends, whether `claude`
   exited, hit the run's timeout or was taken back, the runner kills the group and
   then every descendant of its own process by walking `/proc`, which also reaches
   what left the group or the session (`setsid`, a double fork), and waits up to 5
   seconds for them to be gone. The same sweep runs before a run starts. Nothing
   the agent started (a build, a test run, a background shell) keeps running
   into the next run. Linux only: elsewhere only the process group is killed.
6. Each run gets its own directory under `FERRFLEET_WORKING_DIR`, removed when
   the run is over, so the next run never clones into a used checkout.

One process executes one run at a time. To run several at once, start several
processes, each with its own working directory.

### Ephemeral runners

`ferrfleet-runner agent --ephemeral` takes one run and exits, so each run starts
on a clean machine and an orchestrator (a Kubernetes Job, an autoscaled VM)
replaces the process. It exits `0` when the run completed successfully or
FerrFleet took it back, and `1` when the run failed, the runner could not execute
it, or the pool token was refused.

### Stopping a runner

On `SIGTERM` or `SIGINT` the runner stops polling. A run in progress is left to
finish, within the run's own timeout, and its heartbeats carry on until then. `claude`
runs in its own process group, so a Ctrl-C in the terminal does not reach it.
Give the process a grace period that matches your agents' timeout. If it is
killed before that, the heartbeats stop and FerrFleet settles the run itself
after the lease lapses: a run not yet claimed goes back to the pool, a claimed
one is marked failed rather than run twice.

`ferrfleet-runner` without a subcommand executes a single run and does not wait
for it: on `SIGTERM` or `SIGINT` it kills `claude` and everything it started, and
exits `1`. FerrFleet settles the run after the lease lapses, as above.

The formal verification image is maintained in the private ferrfleet-runner-images repository.

## Run a pool on Kubernetes

The chart in [`charts/ferrfleet-runner`](charts/ferrfleet-runner) runs a pool with
[KEDA](https://keda.sh): a `ScaledJob` asks FerrFleet how many runs of the pool are
waiting (`GET /runner-pools/queue`, with the pool token) and starts one Job per
waiting run, each running `agent --ephemeral`. Nothing waiting, nothing runs. KEDA
must already be installed in the cluster.

Put both credentials in a Secret, then install the chart from GHCR:

```bash
kubectl create namespace ferrfleet
kubectl -n ferrfleet create secret generic ferrfleet-pool \
  --from-literal=pool-token="$FERRFLEET_POOL_TOKEN" \
  --from-literal=anthropic-api-key="$ANTHROPIC_API_KEY"

helm install ferrfleet-runner oci://ghcr.io/ferrlabs/charts/ferrfleet-runner \
  --namespace ferrfleet \
  --set poolToken.existingSecret=ferrfleet-pool \
  --set claudeCredential.existingSecret=ferrfleet-pool
```

Charts are published to `oci://ghcr.io/ferrlabs/charts/ferrfleet-runner` by the
release workflow, under the same version as the image, and signed with cosign the
same way. A chart's `appVersion` is its runner version, which is the image tag it
uses unless you set one.

The pod matches the Jobs FerrFleet runs in its own cluster: uid 1000, a read-only
root filesystem, every capability dropped, `HOME` on a writable `/tmp` and runs in
an `emptyDir` at `/workdir`. The service account it creates carries no RBAC and
mounts no token, because the runner never talks to the Kubernetes API.

| Value | Default | What |
| --- | --- | --- |
| `mode` | `scaledJob` | `scaledJob` needs KEDA. `deployment` runs `deployment.replicas` long-lived runners (`agent`, not ephemeral) and needs nothing else. |
| `apiUrl` | `https://api.ferrfleet.com` | The FerrFleet API, for runs and for the queue depth. |
| `poolToken.existingSecret` | | A Secret holding the pool token. |
| `poolToken.key` | `pool-token` | Its key in that Secret. |
| `poolToken.value` | | The token itself, written to a Secret the chart creates. Prefer `existingSecret`, so the token stays out of your values files. |
| `claudeCredential.env` | `ANTHROPIC_API_KEY` | The variable `claude` reads it from. |
| `claudeCredential.existingSecret` | | A Secret holding the credential. |
| `claudeCredential.key` | `anthropic-api-key` | Its key in that Secret. |
| `claudeCredential.value` | | The credential itself, same as `poolToken.value`. |
| `image.repository` | `ghcr.io/ferrlabs/ferrfleet/runner` | |
| `image.tag` | the chart's `appVersion` | |
| `image.digest` | | Pins the image by digest, and wins over the tag. |
| `scaledJob.pollingInterval` | `10` | Seconds between two queue reads. |
| `scaledJob.minReplicaCount` | `0` | Jobs kept running with nothing waiting. |
| `scaledJob.maxReplicaCount` | `10` | Most runs executing at once. |
| `scaledJob.ttlSecondsAfterFinished` | `3600` | How long a finished Job and its logs stay. |
| `deployment.replicas` | `2` | Runners in `deployment` mode. |
| `terminationGracePeriodSeconds` | `1800` | Time a stopping runner has to finish its run. Match your agents' timeout. |
| `resources` | requests `500m`, `512Mi`, `1Gi` ephemeral storage; limits `2` CPU, `2Gi`, `12Gi` ephemeral storage | The managed runner's CPU and memory, with room for a checkout in ephemeral storage. |
| `workdirSizeLimit` | `10Gi` | Size of the `/workdir` emptyDir a run clones into. |
| `tmpSizeLimit` | `512Mi` | Size of the `/tmp` emptyDir, which is also `HOME`. |
| `extraEnv` | `[]` | More environment for the runner, for instance `HTTPS_PROXY`. |
| `serviceAccount.create`, `.name`, `.annotations` | `true`, release name, `{}` | |
| `nodeSelector`, `tolerations`, `affinity` | empty | |
| `podSecurityContext`, `securityContext` | see above | |
| `networkPolicy.enabled` | `false` | Creates a `NetworkPolicy` for the runner pods, see below. Needs a CNI that enforces them. |
| `networkPolicy.blockedCidrs` | RFC1918, `100.64.0.0/10`, `169.254.0.0/16` | Ranges the internet egress rule excludes. Add your pod and service CIDRs if they are public ranges. |
| `networkPolicy.extraEgress` | `[]` | More egress rules, appended as written, for instance an in-cluster proxy. |
| `podAnnotations`, `podLabels`, `imagePullSecrets`, `fullnameOverride` | empty | |

The scaler uses KEDA's `accurate` strategy: `waiting` already leaves out the runs
a Job holds, so nothing is counted twice. Upgrading the release replaces the Job
template without killing the Jobs already running a run.

### Restricting the network

Agents run with `bypassPermissions` and read PR and ticket content, so a
prompt-injected agent has the network position of the pod. With
`networkPolicy.enabled=true` the chart denies all ingress and allows egress only
to DNS on port 53 and to the internet outside `networkPolicy.blockedCidrs`. That
keeps the pod away from in-cluster services and the cloud metadata endpoint
(`169.254.169.254`). It is off by default so existing installs keep working; it
only takes effect on a CNI that enforces `NetworkPolicy`.

If you route through a proxy inside the cluster, allow it with `extraEgress`:

```yaml
networkPolicy:
  enabled: true
  extraEgress:
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: proxy
      ports:
        - protocol: TCP
          port: 3128
```

### Which Claude credential

Use an Anthropic API key, from an Anthropic Console workspace kept for these runs,
so their spend and rate limits show on their own. The chart passes it to the
runners as `ANTHROPIC_API_KEY`. It stays in your cluster: the runner never sends
it to FerrFleet.

## Private Grafana

A `grafana` connector marked as reached through a runner pool runs `mcp-grafana`
next to the agent, so the call to Grafana leaves from your network. The image
ships the upstream static binary, pinned by digest, at `/usr/local/bin/mcp-grafana`.

It needs the image: the Helm chart, or the action in `docker` mode. The action's
`binary` mode has no `mcp-grafana`.

With `networkPolicy.enabled`, the default `blockedCidrs` cover RFC1918, so allow
the Grafana address with `extraEgress`:

```yaml
networkPolicy:
  enabled: true
  extraEgress:
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: monitoring
      ports:
        - protocol: TCP
          port: 3000
```

## Run a pool with Docker Compose

For a host without Kubernetes,
[`examples/compose`](examples/compose/docker-compose.yml) runs a fixed number of
long-lived runners with the same hardening as the chart: read-only root, no
capabilities, a tmpfs `/tmp`, and a volume of its own per replica for runs.

```bash
cd examples/compose
cp .env.example .env
$EDITOR .env
docker compose up -d
```

`.env` holds the pool token and the Anthropic API key, so keep it out of version
control (this repository ignores it). `RUNNER_REPLICAS` sets how many runners
start, `RUNNER_TAG` which image they run. `stop_grace_period` is 30 minutes, so
`docker compose down` lets runs in progress finish first.

## Fake runner for tests

`ghcr.io/ferrlabs/ferrfleet/runner-fake` is the same runner binary with no Claude CLI and no credentials. Its `claude` is a shell stub that replays a canned stream-json transcript and opens no socket. Set it as `FERRFLEET_RUNNER_IMAGE` to exercise a workflow without an LLM.

Put `fake-scenario:<name>` anywhere in the prompt to pick the transcript. No marker, or an unknown one, plays `success`.

| Scenario | Outcome |
| --- | --- |
| `success` | Tool call and result, exit 0 |
| `failure` | Application error, exit 1 |
| `rate-limit` | Provider 429 error, exit 1 |
| `session-limit` | "You've hit your session limit" message, exit 1 |
| `question` | Records a result with `questions` for the user to answer |
| `structured` | Records a FerrTrack AI `create` reply as the result |

Transcripts live in `fake/scenarios/`. A scenario with a `<name>.result.json` also runs `ferrfleet-runner result` on it, as an agent would.

## What is in here

`shared/` is the contract: the shapes the API and the runner agree on
(`RunConfig`, `ExecutorEvent`, `Checkout`, `RunResult`). It is public for the
same reason the runner is, and the API consumes this crate rather than a copy.

`runner/` is the process itself. It targets Linux: `workspace.rs` uses
`std::os::unix` to lock down the `GIT_ASKPASS` helper's permissions, so it does
not build on Windows.

## Verifying what you pull

Images are signed with cosign and carry an SBOM. Pin by digest rather than by
tag, and verify before you run:

```bash
cosign verify ghcr.io/ferrlabs/ferrfleet/runner:1 \
  --certificate-identity-regexp '^https://github.com/FerrLabs/FerrFleet-Runner/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

The chart is signed the same way, so the same check applies to
`ghcr.io/ferrlabs/charts/ferrfleet-runner:<version>`.

Every release carries `checksums.txt` over its binaries, and a cosign bundle
over that file. The action checks the hash, which catches a truncated download.
The signature is what catches a swapped asset, and checking it is on you:

```bash
cosign verify-blob checksums.txt \
  --bundle checksums.txt.bundle \
  --certificate-identity-regexp '^https://github.com/FerrLabs/FerrFleet-Runner/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
sha256sum --check --strict checksums.txt
```

## Building it yourself

```bash
cargo build --release --bin ferrfleet-runner
```

No private registry and no credentials: every dependency is public. That is
deliberate, and worth keeping true.

Fuzz targets live in `fuzz/`: `cargo +nightly fuzz run <target>`. CI runs them nightly.

## Releasing

Tag a full version and push it. The workflow builds, pushes, signs with cosign
and attaches an SBOM, tagging the image `1.2.3`, `1` and `latest`. It packages
the chart with that same version as both its `version` and `appVersion` (the
committed `Chart.yaml` carries placeholders), pushes it to
`oci://ghcr.io/ferrlabs/charts` and signs it by digest. It also builds the static musl binaries for x86_64 and aarch64, and publishes a GitHub
release carrying them, their `checksums.txt` and its cosign bundle. That release
is what `mode: binary` downloads, so a version with no release cannot be used
that way.

```bash
git tag -a v1.2.3 -m "..." && git push origin v1.2.3
```

Then repoint the moving major tag, which is what
`uses: FerrLabs/FerrFleet-Runner@v1` resolves against:

```bash
git tag -f v1 && git push -f origin v1
```

That one deliberately does not trigger a release: the workflow matches
`v*.*.*` only, so moving it rebuilds nothing.

## Licence

Apache-2.0. See [LICENSE](LICENSE).
