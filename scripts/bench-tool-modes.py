#!/usr/bin/env python3
"""Compare compact and direct tools on long GUI tasks in OpenCode, Claude Code and Codex.

Each trial has a private KWin session and five windows to finish. The next
window opens only after the fixture's own callbacks confirm the current one.
Results: docs/evals/2026-12-31-tool-modes.md
"""

import argparse
import concurrent.futures
import importlib.util
import json
import os
import random
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
spec = importlib.util.spec_from_file_location(
    "bench", ROOT / "scripts/bench-desktops.py"
)
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)
from desktop_bench_workloads import workload

CODEX_CACHE = Path.home() / ".codex/models_cache.json"
CHAINS = {
    "a": ["shipping", "tree", "twin", "canvas", "wizard"],
    "b": ["menu", "search", "checklist", "editor", "context"],
    "c": ["settings", "celledit", "qt_invoice", "slider", "gtk4_form"],
}
MODELS = {
    "opencode": "openai/gpt-6.3-astra#medium",
    "claude": "claude-sonnet-5-6",
    "codex": "gpt-6.3-astra",
}
MODES = ("compact", "direct")
SETTLE = 4
SESSION_KEYS = (
    "AT_SPI",
    "COMPUTER_USE_MCP",
    "DBUS",
    "GDK",
    "GTK",
    "KDE",
    "MOZ",
    "NO_AT",
    "PIPEWIRE",
    "QT",
    "SDL",
    "WAYLAND",
    "XDG",
    "PATH",
    "LANG",
)


class Steps(threading.Thread):
    """Shows one fixture at a time and advances on its receiver's success."""

    def __init__(self, out, chain, seed, env):
        super().__init__(daemon=True)
        self.out, self.names, self.seed, self.env = out, CHAINS[chain], seed, env
        self.stop = threading.Event()
        self.index, self.done, self.error = -1, [], None
        self.open_next()

    def state(self, index):
        return json.loads((self.out / f"step-{index + 1}.json").read_text())

    def open_next(self):
        self.index += 1
        with (self.out / f"step-{self.index + 1}.stderr").open("wb") as err:
            self.fixture = subprocess.Popen(
                [
                    sys.executable,
                    str(ROOT / "scripts/fixtures/deep-desktop-bench.py"),
                    "--task",
                    self.names[self.index],
                    "--seed",
                    str(self.seed),
                    "--state",
                    str(self.out / f"step-{self.index + 1}.json"),
                ],
                stdout=subprocess.PIPE,
                stderr=err,
                env=self.env,
            )
        if self.fixture.stdout.readline() != b"READY\n":
            raise RuntimeError(f"fixture {self.names[self.index]} not ready")

    def run(self):
        try:
            while not self.stop.wait(0.2):
                if len(self.done) > self.index or not self.state(self.index)["success"]:
                    continue
                self.done.append(time.monotonic())
                if self.index + 1 < len(self.names):
                    self.stop.wait(SETTLE)
                    bench.terminate(self.fixture)
                    self.open_next()
        except Exception as error:
            self.error = repr(error)

    def close(self):
        self.stop.set()
        self.join(timeout=20)
        bench.terminate(self.fixture)


def host(args, name, mode, out, home, prompt):
    """Returns the command and environment for one isolated host run."""
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(
            ("OPENCODE", "CLAUDE", "ANTHROPIC", "CODEX", "OPENAI", "T3", "SLEEV")
        )
        and k.upper() not in ("HTTPS_PROXY", "HTTP_PROXY", "NODE_EXTRA_CA_CERTS")
    }
    session = [f"{k}={v}" for k, v in env.items() if k.startswith(SESSION_KEYS)]
    server = [
        "env",
        *session,
        sys.executable,
        str(ROOT / "scripts/bench-mcp-proxy.py"),
        "--journal",
        str(out / "mcp.jsonl"),
        "--",
        str(args.binary),
        "mcp",
        *(["--compact-tools"] if mode == "compact" else []),
    ]
    env.update(
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / "config"),
        XDG_DATA_HOME=str(home / "data"),
        XDG_CACHE_HOME=str(home / "cache"),
        XDG_STATE_HOME=str(home / "state"),
    )
    if name == "opencode":
        config = {
            "$schema": "https://opencode.ai/config.json",
            "plugins": [],
            "update": "disable",
            "share": "disabled",
            "providers": {
                "openai": {
                    "settings": {
                        "apiKey": f"{{file:{args.key_file}}}",
                        "baseURL": f"{args.base_url}/v1",
                        "transport": "http",
                    }
                }
            },
            "mcp": {
                "servers": {
                    "computer_use": {
                        "type": "local",
                        "command": server,
                        "enabled": True,
                        "codemode": False,
                        "timeout": {
                            "startup": 40000,
                            "catalog": 40000,
                            "execution": 120000,
                        },
                    }
                }
            },
            "permissions": [
                {"action": "*", "resource": "*", "effect": "deny"},
                {"action": "computer_use_*", "resource": "*", "effect": "allow"},
            ],
        }
        (home / "opencode.json").write_text(json.dumps(config))
        env.update(
            OPENCODE_DISABLE_PROJECT_CONFIG="1",
            OPENCODE_CONFIG_DIR=str(home),
            OPENCODE_CONFIG_CONTENT="{}",
            OPENCODE_DB=str(home / "opencode.db"),
            OPENCODE_DISABLE_FILEWATCHER="1",
            OPENCODE_TEST_HOME=str(home),
        )
        return [
            "opencode",
            "run",
            "--standalone",
            "--model",
            MODELS[name],
            "--format",
            "json",
            "--title",
            "bench",
            prompt,
        ], env
    if name == "claude":
        (home / "mcp.json").write_text(
            json.dumps(
                {
                    "mcpServers": {
                        "computer_use": {
                            "type": "stdio",
                            "command": server[0],
                            "args": server[1:],
                        }
                    }
                }
            )
        )
        env.update(
            CLAUDE_CONFIG_DIR=str(home / "claude"),
            ANTHROPIC_BASE_URL=args.base_url,
            ANTHROPIC_AUTH_TOKEN=args.key_file.read_text().strip(),
            ENABLE_TOOL_SEARCH="true",
            CLAUDE_CODE_PROMPT_CACHE_TTL="1h",
            MCP_TIMEOUT="40000",
            MCP_TOOL_TIMEOUT="120000",
            CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
        )
        return [
            "claude",
            "-p",
            "--model",
            MODELS[name],
            "--effort",
            "medium",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            str(home / "mcp.json"),
            "--tools",
            "ToolSearch",
            "--allowedTools",
            "mcp__computer_use",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--output-format",
            "stream-json",
            "--verbose",
            "--",
            prompt,
        ], env
    (home / "models_cache.json").write_bytes(CODEX_CACHE.read_bytes())
    (home / "config.toml").write_text(f"""
model = "{MODELS[name]}"
model_reasoning_effort = "medium"
model_provider = "bench"
[model_providers.bench]
name = "Benchmark"
base_url = "{args.base_url}/v1"
wire_api = "responses"
supports_websockets = false
[model_providers.bench.auth]
command = "/usr/bin/cat"
args = ["{args.key_file}"]
[features]
shell_tool = false
[mcp_servers.computer_use]
command = "env"
args = {json.dumps(server[1:])}
startup_timeout_sec = 40
tool_timeout_sec = 120
default_tools_approval_mode = "approve"
""")
    env.update(CODEX_HOME=str(home))
    return [
        "codex",
        "exec",
        "--json",
        "--skip-git-repo-check",
        "--ephemeral",
        "--sandbox",
        "read-only",
        prompt,
    ], env


def usage(name, events):
    """Token totals over a trial, with cached tokens included in `input`."""
    if name == "opencode":
        parts = [e["part"] for e in events if e.get("type") == "step_finish"]
        tokens = [part["tokens"] for part in parts]
        uncached = sum(t["input"] + t["cache"]["write"] for t in tokens)
        return dict(
            input=uncached + sum(t["cache"]["read"] for t in tokens),
            uncached=uncached,
            output=sum(t["output"] + t["reasoning"] for t in tokens),
            cost=sum(part["cost"] for part in parts),
        )
    if name == "claude":
        result = next((e for e in events if e.get("type") == "result"), None)
        if result is None:
            return dict(input=0, uncached=0, output=0, cost=None)
        total = result["usage"]
        uncached = total["input_tokens"] + total["cache_creation_input_tokens"]
        return dict(
            input=uncached + total["cache_read_input_tokens"],
            uncached=uncached,
            output=total["output_tokens"],
            cost=result["total_cost_usd"],
        )
    turns = [e["usage"] for e in events if e.get("type") == "turn.completed"]
    total = sum(turn["input_tokens"] for turn in turns)
    return dict(
        input=total,
        uncached=total - sum(turn["cached_input_tokens"] for turn in turns),
        output=sum(turn["output_tokens"] for turn in turns),
        cost=None,
    )


def inside(args, host_name, mode, chain, seed):
    out = args.out.resolve()
    home = Path(os.environ["XDG_RUNTIME_DIR"]) / "home"
    (home / "work").mkdir(parents=True, mode=0o700)
    names = CHAINS[chain]
    goals = "\n".join(
        f"{i}. {workload(task, seed)['goal']}" for i, task in enumerate(names, 1)
    )
    skill = (
        (ROOT / "skills/computer-use-mcp/SKILL.md")
        .read_text()
        .split("---\n", 2)[2]
        .strip()
    )
    prompt = f"""Use only the computer_use MCP tools to finish these {len(names)} steps, in order, in the app "Desktop Benchmark":

{goals}

Each step has its own window, already open for step 1. A few seconds after a step is really done, its window closes by itself and the next step's window opens. If the window stays, the step is not finished. The last step's window stays open.
Use the default desktop: it is a private headless session with nobody at it. Do not launch apps or another desktop, and do not close windows or save files unless a step says so.
Stop after the last step and report briefly.

<skill name="computer-use-mcp">
{skill}
</skill>"""
    (out / "prompt.txt").write_text(prompt)
    steps = Steps(out, chain, seed, os.environ.copy())
    command, env = host(args, host_name, mode, out, home, prompt)
    steps.start()
    started = time.monotonic()
    timed_out = False
    try:
        with (
            (out / "events.jsonl").open("wb") as events,
            (out / "host.stderr").open("wb") as err,
        ):
            model = subprocess.Popen(
                command,
                cwd=home / "work",
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=events,
                stderr=err,
            )
            try:
                model.wait(timeout=args.timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
            finally:
                bench.terminate(model)
        seconds = time.monotonic() - started
        time.sleep(1)
    finally:
        steps.close()
    events = [
        json.loads(l)
        for l in (out / "events.jsonl").read_text().splitlines()
        if l.startswith("{")
    ]
    calls = [r for r in bench.rows(out / "mcp.jsonl") if r["method"] == "tools/call"]
    states = [steps.state(i) for i in range(steps.index + 1)]
    (out / "summary.json").write_text(
        json.dumps(
            dict(
                host=host_name,
                mode=mode,
                chain=chain,
                seed=seed,
                model=MODELS[host_name],
                steps=len(steps.done),
                of=len(names),
                success=len(steps.done) == len(names)
                and not any(s["unsafe_action"] for s in states),
                stuck_on=None if len(steps.done) == len(names) else names[steps.index],
                step_seconds=[
                    round(b - a, 1) for a, b in zip([started, *steps.done], steps.done)
                ],
                wrong=sum(s["wrong_submissions"] for s in states),
                unsafe=sum(s["unsafe_action"] for s in states),
                seconds=round(seconds, 1),
                timed_out=timed_out,
                exit_code=model.returncode,
                harness_error=steps.error,
                calls=len(calls),
                help=sum(r["name"] == "help" for r in calls),
                errors=sum(r["error"] for r in calls),
                tool_seconds=round(sum(r["seconds"] for r in calls), 1),
                text_bytes=sum(r["text_bytes"] for r in calls),
                images=sum(r["image_bytes"] > 0 for r in calls),
                binary_sha256=bench.digest(args.binary),
                **usage(host_name, events),
            ),
            indent=1,
        )
    )


def trial(args, host_name, mode, chain, seed):
    out = args.out.resolve() / f"{host_name}-{mode}-{chain}-{seed}"
    out.mkdir(parents=True)
    command = [
        str(ROOT / "scripts/run-isolated-session.sh"),
        "--width",
        "1280",
        "--height",
        "800",
        "--",
        sys.executable,
        "-B",
        __file__,
        str(out),
        "--inside",
        host_name,
        mode,
        chain,
        str(seed),
        "--timeout",
        str(args.timeout),
        "--binary",
        str(args.binary),
        "--base-url",
        args.base_url,
        "--key-file",
        str(args.key_file),
    ]
    with (out / "runner.log").open("wb") as log:
        process = subprocess.Popen(command, stdout=log, stderr=log)
        try:
            process.wait(timeout=args.timeout + 120)
        except subprocess.TimeoutExpired:
            pass
        finally:
            bench.terminate(process)
    path = out / "summary.json"
    s = (
        json.loads(path.read_text())
        if path.exists()
        else {"harness_error": f"no summary, exit {process.returncode}"}
    )
    print(
        out.name,
        {
            k: s.get(k)
            for k in (
                "steps",
                "success",
                "seconds",
                "calls",
                "errors",
                "wrong",
                "input",
                "cost",
                "stuck_on",
                "exit_code",
                "timed_out",
                "harness_error",
            )
        },
        flush=True,
    )


def report(out):
    rows = [json.loads(path.read_text()) for path in out.glob("*/summary.json")]
    cells = {}
    for row in rows:
        cells.setdefault((row["host"], row["mode"]), []).append(row)
    for (name, mode), cell in sorted(cells.items()):
        middle = {
            key: statistics.median(row[key] for row in cell)
            for key in ("seconds", "calls", "images", "input", "uncached", "output")
        }
        costs = [row["cost"] for row in cell if row["cost"] is not None]
        cost = f"mean cost ${statistics.mean(costs):.3f}" if costs else "no cost"
        passed = sum(row["success"] for row in cell)
        print(f"{name} {mode}: {passed}/{len(cell)} passed, medians {middle}, {cost}")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("out", type=Path)
    p.add_argument("--hosts", nargs="+", default=list(MODELS))
    p.add_argument("--modes", nargs="+", default=list(MODES))
    p.add_argument("--chains", nargs="+", default=list(CHAINS))
    p.add_argument("--seeds", nargs="+", type=int, default=[101, 102])
    p.add_argument("--jobs", type=int, default=4)
    p.add_argument("--timeout", type=int, default=900)
    p.add_argument(
        "--binary", type=Path, default=ROOT / "vendor/bin/computer-use-mcp"
    )
    p.add_argument(
        "--base-url", required=True, help="Gateway serving both model APIs, without /v1"
    )
    p.add_argument("--key-file", type=Path, required=True)
    p.add_argument("--inside", nargs=4, help=argparse.SUPPRESS)
    args = p.parse_args()
    args.binary, args.key_file = args.binary.resolve(), args.key_file.resolve()
    os.umask(0o077)
    if args.inside:
        *cell, seed = args.inside
        return inside(args, *cell, int(seed))
    schedule = []
    # Pair the modes back to back so provider load affects both alike.
    pairs = [(h, c, s) for s in args.seeds for c in args.chains for h in args.hosts]
    random.Random(7).shuffle(pairs)
    for n, (h, c, s) in enumerate(pairs):
        modes = args.modes if n % 2 else args.modes[::-1]
        schedule += [(h, m, c, s) for m in modes]
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        list(pool.map(lambda t: trial(args, *t), schedule))
    report(args.out)


if __name__ == "__main__":
    main()
