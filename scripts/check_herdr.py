"""Check the installed plugin against the latest stable Herdr on a native runner."""

from contextlib import ExitStack
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import urllib.request
import zipfile

from package import TARGETS

PLUGIN = "herdr-idle-inhibitor"


def download(release, directory):
    host = subprocess.check_output(["rustc", "-vV"], text=True).splitlines()
    if f"host: {release['target']}" not in host:
        raise RuntimeError(f"Not a native {release['target']} job: {host}")
    with urllib.request.urlopen(release["url"], timeout=60) as response:
        data = response.read()
    digest = "sha256:" + hashlib.sha256(data).hexdigest()
    if digest != release["digest"]:
        raise RuntimeError(f"Herdr download checksum mismatch: {digest}")
    if os.name == "nt":
        # Windows needs the ConPTY files next to herdr.exe as well.
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            archive.extractall(directory)
        binary = directory / "herdr.exe"
    else:
        binary = directory / "herdr"
        binary.write_bytes(data)
        binary.chmod(0o755)
    version = subprocess.check_output([binary, "--version"], text=True, timeout=10).strip()
    if version != "herdr " + release["tag"].removeprefix("v"):
        raise RuntimeError(f"Expected {release['tag']}, downloaded {version}")
    print(version, release["target"], digest)
    return binary


def samples(description, read):
    deadline = time.monotonic() + 25
    while True:
        value = read()
        yield value
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Waiting for {description}; last observation: {value}")
        time.sleep(0.2)


class CompatibilityCheck:
    def __init__(self, herdr, home):
        self.herdr = herdr
        self.home = home
        self.servers = {}
        self.panes = {}
        self.instance = None
        self.snapshots = 0
        self.hints = 0

    def command(self, session, *args):
        prefix = [self.herdr] if not session else [self.herdr, "--session", session]
        return [*prefix, *args]

    def cli(self, *args, session=""):
        return subprocess.check_output(self.command(session, *args), encoding="utf-8", timeout=15)

    def registration(self, session=""):
        reply = self.cli("plugin", "list", "--plugin", PLUGIN, "--json", session=session)
        plugin, = json.loads(reply)["result"]["plugins"]
        root = Path(plugin["plugin_root"]).resolve(strict=True)
        if (
            plugin["plugin_id"] != PLUGIN
            or plugin["enabled"] is not True
            or not root.is_relative_to(self.home)
            or plugin["source"]["resolved_commit"] != os.environ["GITHUB_SHA"]
        ):
            raise RuntimeError(f"Unexpected installation: {plugin}")
        return root

    def install(self, target):
        command = self.command("", "plugin", "install", os.environ["GITHUB_REPOSITORY"],
                               "--ref", os.environ["GITHUB_SHA"], "--yes")
        subprocess.run(command, check=True, timeout=1200)
        self.root = self.registration()
        self.binary = self.root / "target" / "release" / TARGETS[target][1]
        if self.status() is not None:
            raise RuntimeError("Monitor already running before Herdr startup")

    def check_servers(self):
        for session, server in self.servers.items():
            if server.poll() is not None:
                raise RuntimeError(f"Herdr {session or 'default'} exited: {server.returncode}")

    def status(self):
        query = subprocess.run([self.binary, "status", "--json"], stdout=subprocess.PIPE, timeout=10)
        status = json.loads(query.stdout)
        if query.returncode == 3:
            if status["available"] is False and status["error"]["code"] == "monitor_unavailable":
                return None
        query.check_returncode()
        if status["available"] is not True:
            raise RuntimeError(status)
        return status

    def commands(self, session):
        reply = self.cli("plugin", "log", "list", "--plugin", PLUGIN, session=session)
        return json.loads(reply)["result"]["logs"]

    def expect_hooks(self, session, events, before=()):
        # workspace.created also registers the server. A higher global count
        # alone cannot tell us whether an agent event invoked the plugin.
        description = f"{session or 'default'}: {sorted(events)}"
        for logs in samples(description, lambda: self.commands(session)):
            new = [log for log in logs if log["log_id"] not in before and log.get("event") in events]
            for log in new:
                if log["status"] == "failed":
                    raise RuntimeError(f"Herdr hook failed: {log}")
            if events == {log["event"] for log in new if log["status"] == "succeeded"}:
                print(f"{description} succeeded")
                return

    def remember(self, status):
        self.instance = status["monitor"]["instance_id"]
        counters = status["diagnostics"]["counters"]
        self.snapshots = counters["snapshot_valid"]
        self.hints = counters["hints_received"]

    def observe(self, working):
        for status in samples(f"{working} working, {len(self.servers)} servers", self.status):
            self.check_servers()
            if status is None:
                continue
            observation = status["observation"]
            counters = status["diagnostics"]["counters"]
            if self.instance is not None and status["monitor"]["instance_id"] != self.instance:
                raise RuntimeError("Session or agent change replaced the shared monitor")
            # Check the monitor's own fresh data as well as Herdr's command log.
            if (
                counters["snapshot_valid"] > self.snapshots
                and counters["hints_received"] > self.hints
                and status["control"]["paused"] is False
                and observation["complete"] is True
                and observation["servers_current"] == len(self.servers)
                and observation["working_agents_observed"] == working
                and observation["work"] == ("working" if working else "none")
                and status["inhibition"]["desired"] is bool(working)
                and status["inhibition"]["reason"] == ("working" if working else "no_work")
            ):
                self.remember(status)
                print(f"monitor={self.instance} servers={len(self.servers)} working={working} "
                      f"desired={status['inhibition']['desired']} snapshots={self.snapshots} hooks={self.hints}")
                return

    def start_session(self, session, working):
        self.servers[session] = subprocess.Popen(self.command(session, "server"), stdin=subprocess.DEVNULL)
        # Nothing may create a workspace or explicitly start the monitor before this assertion.
        self.observe(working)
        self.expect_hooks(session, {"startup"})
        if self.registration(session) != self.root:
            raise RuntimeError("Sessions did not share the same plugin installation")
        result = json.loads(self.cli("workspace", "create", session=session))["result"]
        self.panes[session] = result["root_pane"]
        self.expect_hooks(session, {"workspace.created"})

    def report(self, session, state, working, *, first=False):
        pane = self.panes[session]
        before = {log["log_id"] for log in self.commands(session)}
        # A custom label disappears when Herdr sees the shell prompt. Use a
        # known label with our own source, not the built-in integration or an AI process.
        self.cli("pane", "report-agent", pane["pane_id"], "--source", "inhibitor-ci",
                 "--agent", "pi", "--state", state, session=session)
        agents = json.loads(self.cli("agent", "list", session=session))["result"]["agents"]
        reported = [(a["terminal_id"], a["agent_status"]) for a in agents]
        if reported != [(pane["terminal_id"], state)]:
            raise RuntimeError(f"Herdr did not report {state} in {session or 'default'}: {reported}")
        print(f"{session or 'default'}: {state}")
        events = {"pane.agent_status_changed"}
        if first:
            events.add("pane.agent_detected")
        self.expect_hooks(session, events, before)
        self.observe(working)

    def disable(self):
        # During cleanup either server may have exited. Disable via a survivor,
        # and still wait for shutdown if the last server has already gone away.
        for session, server in self.servers.items():
            if server.poll() is None:
                self.cli("plugin", "disable", PLUGIN, session=session)
                break
        for status in samples("monitor shutdown", self.status):
            if status is None:
                self.instance = None
                self.snapshots = self.hints = 0
                print("disabled: monitor unavailable")
                return

    def indicator(self, session, expected):
        if expected == "OFF":
            # A fresh idle snapshot can precede the native release acknowledgment.
            for status in samples("idle without a held request", self.status):
                if (status and status["inhibition"]["resource_owned"] is False
                        and status["inhibition"]["request_state"] == "none"):
                    break
        server = json.loads(self.cli("status", "server", "--json", session=session))
        launcher = self.home / "state" / "herdr" / "bin" / self.binary.name
        for ready in samples("tab command installation", launcher.is_file):
            if ready:
                break
        env = dict(os.environ, HERDR_BIN_PATH=str(self.herdr), HERDR_SOCKET_PATH=server["socket"])
        result = subprocess.check_output([launcher, "status", "--indicator"], env=env, encoding="utf-8", timeout=5)
        allowed = {f"☕ {expected}\n"}
        if expected != "UNKNOWN":
            allowed.add(f"☕ {expected}!\n")
        if result not in allowed:
            raise RuntimeError(f"{session or 'default'}: expected {expected}, got {result!a}")
        # Windows runners can use CP1252 for stdout. Validate the UTF-8 icon above, log only the state.
        print(f"{session or 'default'} indicator={result.removeprefix('☕ ').strip()}")

    def exercise(self):
        self.start_session("", 0)
        self.indicator("", "OFF")
        self.report("", "working", 1, first=True)
        self.start_session("work", 1)
        self.report("work", "working", 2, first=True)
        self.report("", "idle", 1)
        self.report("work", "blocked", 0)
        # No work and no outstanding request: stable on headless runners too.
        self.indicator("work", "OFF")
        previous = self.instance
        self.disable()
        self.check_servers()
        self.indicator("", "UNKNOWN")
        self.indicator("work", "UNKNOWN")
        self.cli("plugin", "enable", PLUGIN)
        # A future Herdr might start plugins on enable. Either way the next
        # agent event must run its own hook and yield fresh data, without Start.
        current = self.status()
        if current is not None:
            self.remember(current)
        print(f"after enable, before agent event: monitor={self.instance}")
        self.report("", "working", 1)
        if self.instance == previous:
            raise RuntimeError("The disabled monitor survived re-enabling")
        self.report("", "idle", 0)
        self.indicator("", "OFF")

    def stop_session(self, session, server):
        if server.poll() is None:
            try:
                self.cli("server", "stop", session=session)
                if server.wait(timeout=10) != 0:
                    raise RuntimeError(f"Herdr server stop failed: {server.returncode}")
            finally:
                if server.poll() is None:
                    server.kill()
                    server.wait()

    def close(self):
        # Stop both of our servers even if disabling or the first stop fails.
        with ExitStack() as cleanup:
            for session, server in self.servers.items():
                cleanup.callback(self.stop_session, session, server)
            if self.servers:
                self.disable()


def main():
    release = json.loads(os.environ["HERDR_RELEASE"])
    # The named session also needs room for its Unix socket under the config root.
    parent = os.environ.get("RUNNER_TEMP") if os.name == "nt" else "/tmp"
    with tempfile.TemporaryDirectory(dir=parent, prefix="hi-") as tmp:
        home = Path(tmp).resolve()
        herdr = download(release, home)
        for key in list(os.environ):
            if key.startswith("HERDR_"):
                del os.environ[key]
        # Keep rustup and Cargo usable in the isolated home. Herdr strips
        # HERDR_BIN_PATH from build steps, so _prepare_update needs PATH too.
        os.environ.setdefault("RUSTUP_HOME", str(Path.home() / ".rustup"))
        os.environ.setdefault("CARGO_HOME", str(Path.home() / ".cargo"))
        os.environ.update(HOME=str(home), XDG_CONFIG_HOME=str(home / "config"),
                          XDG_STATE_HOME=str(home / "state"), PATH=str(home) + os.pathsep + os.environ["PATH"])
        check = CompatibilityCheck(herdr, home)
        check.install(release["target"])
        try:
            check.exercise()
        finally:
            check.close()


if __name__ == "__main__":
    main()
