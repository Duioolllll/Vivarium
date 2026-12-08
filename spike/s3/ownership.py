"""S3 ownership evidence, tmux launch and process-tree termination."""
from contextlib import closing
import ctypes
from dataclasses import asdict, dataclass
import os
from pathlib import Path
import re
import secrets
import signal
import sqlite3
import subprocess
import sys
import time

from .probe_vivarium import CG, current_group
from .runtime import module_command, populated, wait_for, write

BOOT_ID = Path("/proc/sys/kernel/random/boot_id")
DUMMY = Path(__file__).with_name("dummy_agent.sh").resolve()
AGENT_ENV = "VIVARIUM_S3_AGENT"
TOKEN_ENV = "VIVARIUM_S3_OWNER"


@dataclass(frozen=True)
class Process:
    pid: int
    comm: str
    state: str
    ppid: int
    pgid: int
    sid: int
    start_ticks: int


@dataclass(frozen=True)
class ProcEvidence:
    process: Process
    cgroup: str


@dataclass(frozen=True)
class Agent:
    agent_id: str
    token: str
    session_id: str
    pane_id: str
    pid: int
    start_ticks: int
    cgroup: str
    inode: int
    boot_id: str


@dataclass(frozen=True)
class Pane:
    agent_id: str
    token: str
    session_id: str
    pane_id: str
    pid: int


def parse_stat(line):
    """Parse Linux stat fields 1–6 and 22, even when comm contains ') '."""
    pid, opening, rest = line.partition(" (")
    comm, closing_paren, tail = rest.rpartition(") ")
    fields = tail.split()
    if not opening or not closing_paren or len(fields) < 20 or len(fields[0]) != 1:
        raise ValueError("invalid /proc stat")
    return Process(int(pid), comm, fields[0], *map(int, fields[1:4]), int(fields[19]))


def process_at(pid):
    try:
        return parse_stat((Path("/proc") / str(pid) / "stat").read_text(errors="replace"))
    except (FileNotFoundError, ProcessLookupError):
        return None


def proc_evidence(pid):
    first = process_at(pid)
    if first is None:
        return None
    try:
        lines = (Path("/proc") / str(pid) / "cgroup").read_text().splitlines()
    except (FileNotFoundError, ProcessLookupError):
        return None
    group = next((line[3:] for line in lines if line.startswith("0::")), None)
    current = process_at(pid)
    if group is not None and current and first.start_ticks == current.start_ticks:
        return ProcEvidence(current, group)
    return None


def descendant(pid, root, members):
    visited = set()
    while pid in members and pid not in visited:
        if pid == root:
            return True
        visited.add(pid)
        pid = members[pid].process.ppid
    return False


def ownership_checks(record, pane, anchor, members, boot_id, inode):
    """Every source must agree; unaccounted cgroup members prevent tree control."""
    if record is None:
        return {"sqlite": False}
    process = anchor.process if anchor else None
    return {
        "sqlite": True,
        "tmux": pane == Pane(record.agent_id, record.token, record.session_id,
                             record.pane_id, record.pid),
        "proc_identity": bool(process and process.state not in {"Z", "X"}
                              and record.boot_id == boot_id
                              and (process.pid, process.start_ticks) ==
                              (record.pid, record.start_ticks)),
        "proc_cgroup": bool(anchor and anchor.cgroup == record.cgroup
                            and inode == record.inode and record.pid in members
                            and members[record.pid].process.start_ticks == process.start_ticks),
        "proc_ancestry": bool(members and all(descendant(pid, record.pid, members)
                                              for pid in members)),
    }


def relative_cgroup(path):
    return "/" + str(path.relative_to(CG))


def group_members(group):
    """Capture live processes in the agent cgroup and its nested cgroups."""
    if not group.is_dir():
        return {}
    members = {}
    for base, _, _ in os.walk(group, onerror=_raise_walk_error):
        directory = Path(base)
        process_file = directory / "cgroup.procs"
        try:
            pids = process_file.read_text().split()
        except FileNotFoundError:
            if directory == group:
                raise
            continue
        uncertain = set()
        for value in pids:
            pid = int(value)
            evidence = proc_evidence(pid)
            if (evidence and evidence.process.state not in {"Z", "X"}
                    and evidence.cgroup == relative_cgroup(directory)):
                members[pid] = evidence
            else:
                uncertain.add(value)
        if uncertain and uncertain.intersection(process_file.read_text().split()):
            raise RuntimeError(f"cannot verify all process identities in {directory}")
    return members


def _raise_walk_error(error):
    raise error


def identity_alive(process):
    current = process_at(process.pid)
    return bool(current and current.start_ticks == process.start_ticks)


def signal_member(evidence, sig):
    """Signal the verified identity using a pidfd that cannot follow PID reuse."""
    try:
        fd = os.pidfd_open(evidence.process.pid)
    except ProcessLookupError:
        return False
    try:
        current = proc_evidence(evidence.process.pid)
        if (current and current.process.start_ticks == evidence.process.start_ticks
                and current.cgroup == evidence.cgroup and current.process.state not in {"Z", "X"}):
            signal.pidfd_send_signal(fd, sig)
            return True
        return False
    except ProcessLookupError:
        return False
    finally:
        os.close(fd)


def set_subreaper():
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))


class Store:
    def __init__(self, path):
        self.path = path
        with closing(self.connect()) as db, db:
            db.execute("""CREATE TABLE IF NOT EXISTS agents (
                agent_id TEXT PRIMARY KEY, token TEXT NOT NULL UNIQUE,
                session_id TEXT NOT NULL, pane_id TEXT NOT NULL, pid INTEGER NOT NULL,
                start_ticks INTEGER NOT NULL, cgroup TEXT NOT NULL, inode INTEGER NOT NULL,
                boot_id TEXT NOT NULL)""")

    def connect(self):
        db = sqlite3.connect(self.path, timeout=5)
        db.row_factory = sqlite3.Row
        return db

    def records(self):
        with closing(self.connect()) as db:
            return {row["agent_id"]: Agent(**row) for row in
                    db.execute("SELECT * FROM agents ORDER BY agent_id")}

    def add(self, record):
        with closing(self.connect()) as db, db:
            db.execute("""INSERT INTO agents VALUES (
                :agent_id, :token, :session_id, :pane_id, :pid,
                :start_ticks, :cgroup, :inode, :boot_id)""", asdict(record))

    def remove(self, agent_id):
        with closing(self.connect()) as db, db:
            db.execute("DELETE FROM agents WHERE agent_id = ?", (agent_id,))


class Ownership:
    def __init__(self, state):
        manager = current_group()
        if (manager is None or manager.name != "manager"
                or not manager.parent.name.startswith("ework-s3-")
                or not manager.parent.name.endswith(".scope")
                or manager.parent.stat().st_uid != os.getuid()):
            raise RuntimeError("expected manager cgroup inside an owned ework-s3-*.scope")
        self.root = manager.parent
        self.state = state
        self.store = Store(state / "agents.sqlite3")
        self.run_token = (state / "run-token").read_text().strip()
        self.boot_id = BOOT_ID.read_text().strip()

    def tmux(self, *args, check=True):
        env = os.environ.copy()
        env.pop("TMUX", None)
        env.pop("TMUX_PANE", None)
        env["TMUX_TMPDIR"] = str(self.state)
        # A systemd-enabled tmux otherwise moves the pane to a sibling scope.
        # Give only this test server an unavailable session bus.
        env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={self.state / 'no-session-bus'}"
        return subprocess.run(
            ["tmux", "-L", self.run_token, "-f", "/dev/null", *args],
            capture_output=True, text=True, timeout=5, check=check, env=env,
        )

    def group(self, agent_id):
        if not re.fullmatch(r"[a-z][a-z0-9-]{0,31}", agent_id):
            raise ValueError(f"invalid agent id: {agent_id!r}")
        return self.root / f"agent-{agent_id}"

    def pane(self, agent_id):
        fmt = "\t".join(("#{session_name}", "#{@vivarium_owner}", "#{session_id}",
                         "#{pane_id}", "#{pane_pid}", "#{pane_dead}", "#{@vivarium_agent}"))
        result = self.tmux("list-panes", "-t", f"=agent-{agent_id}", "-F", fmt, check=False)
        fields = result.stdout.rstrip("\n").split("\t")
        if (result.returncode or len(fields) != 7 or len(result.stdout.splitlines()) != 1
                or fields[0] != f"agent-{agent_id}" or fields[5] != "0"):
            return None
        _, token, session, pane, pid, _, identity = fields
        return Pane(identity, token, session, pane, int(pid))

    def launch(self, agent_id):
        group = self.group(agent_id)
        if agent_id in self.store.records() or group.stat().st_uid != os.getuid() or populated(group):
            raise RuntimeError(f"agent slot is not empty: {agent_id}")
        token = self.run_token + "-" + secrets.token_hex(16)
        markers = self.state / agent_id
        markers.mkdir()
        session = self.tmux(
            "new-session", "-d", "-P", "-F", "#{session_id}", "-s", group.name,
            "-c", str(DUMMY.parents[2]), "-e", f"{AGENT_ENV}={agent_id}",
            "-e", f"{TOKEN_ENV}={token}",
            *module_command("ownership", str(group), str(group.stat().st_ino), markers),
        ).stdout.strip()
        self.tmux("set-option", "-t", session, "@vivarium_agent", agent_id,
                  ";", "set-option", "-t", session, "@vivarium_owner", token)
        pane = self.pane(agent_id)
        if pane is None:
            raise RuntimeError(f"missing pane for {agent_id}")

        def workload_ready():
            error = markers / "bootstrap-error"
            if error.exists():
                raise RuntimeError(error.read_text())
            ready = markers / "detached"
            if ready.exists():
                detached = process_at(int(ready.read_text()))
                if detached and detached.ppid == pane.pid:
                    return detached.pid
            return None

        detached_pid = wait_for(workload_ready, f"{agent_id} detached worker did not become ready")
        anchor = proc_evidence(pane.pid)
        if anchor is None:
            raise RuntimeError(f"missing pane process for {agent_id}")
        record = Agent(agent_id, token, session, pane.pane_id, pane.pid,
                       anchor.process.start_ticks, relative_cgroup(group),
                       group.stat().st_ino, self.boot_id)
        checks, members = self.inspect(record)
        if not all(checks.values()):
            raise RuntimeError(f"launch ownership failed for {agent_id}: {checks}")
        self.store.add(record)
        return {"checks": checks, "members": serialize(members), "detached_pid": detached_pid}

    def inspect(self, record):
        group = self.group(record.agent_id)
        try:
            inode = group.stat().st_ino
        except FileNotFoundError:
            inode = None
        members = group_members(group)
        if relative_cgroup(group) != record.cgroup:
            inode = None
        checks = ownership_checks(record, self.pane(record.agent_id), proc_evidence(record.pid),
                                  members, self.boot_id, inode)
        return checks, members

    def audit(self):
        records = self.store.records()
        identities = {(record.agent_id, record.token) for record in records.values()}
        checks = {}
        rows_without_process = []
        for agent_id, record in records.items():
            checks[agent_id], _ = self.inspect(record)
            if not checks[agent_id]["proc_identity"]:
                rows_without_process.append(agent_id)
        cgroup_orphans = {}
        for group in sorted(self.root.glob("agent-*")):
            if group.is_dir() and group.name.removeprefix("agent-") not in records:
                members = group_members(group)
                if members:
                    cgroup_orphans[group.name] = sorted(members)
        return {
            "recovered": [agent_id for agent_id, evidence in checks.items() if all(evidence.values())],
            "checks": checks,
            "rows_without_process": rows_without_process,
            "cgroup_orphans": cgroup_orphans,
            "token_orphans": token_orphans(self.run_token, identities),
        }

    def stop(self, agent_id):
        record = self.store.records().get(agent_id)
        if record is None:
            return {"controlled": False, "checks": {"sqlite": False}, "stages": []}
        checks, members = self.inspect(record)
        if not all(checks.values()):
            return {"controlled": False, "checks": checks, "stages": [],
                    "measured": serialize(members)}

        group = self.group(agent_id)
        result = {"controlled": True, "checks": checks, "stages": [],
                  "initial": serialize(members)}
        stages = result["stages"]
        seen = {(item.process.pid, item.process.start_ticks): item.process
                for item in members.values()}
        anchor = members[record.pid]
        stages.append({"stage": "graceful", "signal": "SIGUSR1",
                       "sent": signal_member(anchor, signal.SIGUSR1)})
        stages.append({"stage": "grace", "seconds": settle(group, 0.30)})
        if populated(group):
            members = self.recheck(record, seen, stages, "before_sigterm")
            sent = [pid for pid, evidence in sorted(members.items(), reverse=True)
                    if signal_member(evidence, signal.SIGTERM)]
            stages.append({"stage": "sigterm", "sent_pids": sent})
            stages.append({"stage": "term_wait", "seconds": settle(group, 0.20)})
        if populated(group):
            members = self.recheck(record, seen, stages, "after_sigterm")
            # Pin the verified directory so a replacement path cannot become the target.
            fd = os.open(group, os.O_DIRECTORY | os.O_RDONLY)
            try:
                if os.fstat(fd).st_ino != record.inode:
                    raise RuntimeError("agent cgroup changed before cgroup.kill")
                kill = os.open("cgroup.kill", os.O_WRONLY, dir_fd=fd)
                try:
                    os.write(kill, b"1")
                finally:
                    os.close(kill)
            finally:
                os.close(fd)
            stages.append({"stage": "cgroup.kill", "pids": sorted(members)})
        wait_for(lambda: not populated(group), f"{agent_id} cgroup still populated")
        leftovers = serialize(group_members(group))
        live_seen = [asdict(current) for (pid, ticks) in seen
                     if (current := process_at(pid)) and current.start_ticks == ticks
                     and current.state not in {"Z", "X"}]
        stages.append({"stage": "final_recheck", "members": leftovers, "live_seen": live_seen})
        result["observed"] = [asdict(process) for process in seen.values()]
        if not leftovers and not live_seen:
            self.store.remove(agent_id)
        return result

    def recheck(self, record, seen, stages, stage):
        checks, members = self.inspect(record)
        stages.append({"stage": stage, "checks": checks, "members": serialize(members)})
        if not all(checks.values()):
            raise RuntimeError(f"{record.agent_id} ownership lost at {stage}: {checks}")
        seen.update({(item.process.pid, item.process.start_ticks): item.process
                     for item in members.values()})
        return members


def settle(group, seconds):
    start = time.monotonic()
    try:
        wait_for(lambda: not populated(group), "agent has not stopped yet", timeout=seconds)
    except TimeoutError:
        pass
    return time.monotonic() - start


def serialize(members):
    return [asdict(members[pid].process) | {"cgroup": members[pid].cgroup}
            for pid in sorted(members)]


def token_orphans(run_token, identities):
    orphans = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            if entry.stat().st_uid != os.getuid():
                continue
            values = (entry / "environ").read_bytes().split(b"\0")
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue
        env = dict(pair.split(b"=", 1) for pair in values
                   if pair.startswith((b"VIVARIUM_S3_AGENT=", b"VIVARIUM_S3_OWNER=")))
        agent_id = env.get(AGENT_ENV.encode(), b"").decode(errors="replace")
        token = env.get(TOKEN_ENV.encode(), b"").decode(errors="replace")
        if token.startswith(run_token + "-") and (agent_id, token) not in identities:
            orphans.append(int(entry.name))
    return sorted(orphans)


def pane_bootstrap(group, inode, markers):
    manager = current_group()
    if (manager != group.parent / "manager"
            or not group.parent.name.startswith("ework-s3-")
            or not group.parent.name.endswith(".scope")
            or not group.name.startswith("agent-") or group.stat().st_ino != inode
            or group.stat().st_uid != os.getuid()):
        raise RuntimeError(f"refusing to join {group} (from {manager}, expected inode {inode})")
    write(group, "cgroup.procs", os.getpid())
    set_subreaper()
    os.execv("/bin/sh", ["sh", str(DUMMY), str(markers), sys.executable])


if __name__ == "__main__":
    markers = Path(sys.argv[3])
    try:
        pane_bootstrap(Path(sys.argv[1]), int(sys.argv[2]), markers)
    except (OSError, RuntimeError, ValueError) as error:
        (markers / "bootstrap-error").write_text(f"pane bootstrap: {error}")
        raise
