"""S3 crash recovery experiment with a restartable SQLite/tmux daemon."""
from contextlib import contextmanager
from dataclasses import replace
import fcntl
import json
import os
from pathlib import Path
import secrets
import select
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

from .ownership import (
    AGENT_ENV, TOKEN_ENV, Ownership, Process, group_members, identity_alive,
    proc_evidence, process_at, relative_cgroup, set_subreaper,
)
from .probe_vivarium import MIB
from .runtime import module_command, pressure, run_experiment, wait_for, worker, write


def serve(state):
    with (state / "daemon.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        ownership = Ownership(state)
        print(json.dumps({"pid": os.getpid(), "startup": ownership.audit()}), flush=True)
        for line in sys.stdin:
            try:
                request = json.loads(line)
                command = request["command"]
                if command == "audit":
                    response = ownership.audit()
                elif command == "launch":
                    response = ownership.launch(request["agent_id"])
                elif command == "stop":
                    response = ownership.stop(request["agent_id"])
                else:
                    raise ValueError(f"unknown command: {command!r}")
                print(json.dumps({"result": response}), flush=True)
            except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
                print(json.dumps({"error": str(error)}), flush=True)


def receive(child):
    if not select.select([child.stdout], [], [], 15)[0]:
        raise TimeoutError("daemon response timed out")
    line = child.stdout.readline()
    if not line:
        raise RuntimeError(f"daemon closed the response pipe (exit {child.poll()})")
    return json.loads(line)


@contextmanager
def daemon(state):
    with worker(*module_command("daemon_proto", "--serve", state), text=True,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
        try:
            yield child, receive(child)
        finally:
            child.stdin.close()
            child.wait(timeout=5)


def request(child, command, agent_id=None):
    print(json.dumps({"command": command, "agent_id": agent_id}), file=child.stdin, flush=True)
    response = receive(child)
    if "error" in response:
        raise RuntimeError(f"daemon {command}: {response['error']}")
    return response["result"]


def sample(phase):
    sample = {"phase": phase, "true_ms": [], "errors": []}
    for _ in range(5):
        start = time.monotonic_ns()
        try:
            subprocess.run(["/bin/true"], check=True, timeout=2)
        except (OSError, subprocess.SubprocessError) as error:
            sample["errors"].append(f"/bin/true: {error}")
        finally:
            sample["true_ms"].append((time.monotonic_ns() - start) / 1e6)
    for resource in ("memory", "cpu"):
        try:
            sample[resource] = pressure(Path("/proc/pressure") / resource)
        except OSError as error:
            sample["errors"].append(f"{resource} PSI: {error}")
    return sample


def processes(members):
    return [Process(**{key: member[key] for key in Process.__dataclass_fields__})
            for member in members]


def detached_with_ancestry(launch, record):
    members = {member["pid"]: member for member in launch["members"]}
    anchor = members[record.pid]
    detached = members.get(launch["detached_pid"])
    return bool(detached and detached["pgid"] != anchor["pgid"]
                and detached["sid"] != anchor["sid"] and detached["ppid"] == record.pid
                and detached["cgroup"] == anchor["cgroup"] == record.cgroup)


def mismatch(child, state, record, before, kind):
    decision = request(child, "stop", record.agent_id)
    live = sorted(member.pid for member in processes(before) if identity_alive(member))
    markers = {stage: (state / record.agent_id / stage).exists()
               for stage in ("graceful", "term")}
    return {"case": kind, "decision": decision, "surviving_pids": live, "markers": markers,
            "pass": (not decision["controlled"] and not decision["stages"]
                     and len(live) == len(before) and not any(markers.values())
                     and decision["checks"].get(kind) is False)}


def measure_mismatches(child, ownership, scope, record, before, results):
    store = ownership.store
    store.remove(record.agent_id)
    try:
        store.add(replace(record, start_ticks=record.start_ticks + 1))
        results.append(mismatch(child, ownership.state, record, before, "proc_identity"))
    finally:
        store.remove(record.agent_id)
        store.add(record)

    ownership.tmux("set-option", "-t", record.session_id, "@vivarium_owner", "invalid")
    try:
        results.append(mismatch(child, ownership.state, record, before, "tmux"))
    finally:
        ownership.tmux("set-option", "-t", record.session_id, "@vivarium_owner", record.token)

    write(scope.manager, "cgroup.procs", record.pid)
    try:
        result = mismatch(child, ownership.state, record, before, "proc_cgroup")
        result["pane_cgroup_during_refusal"] = relative_cgroup(scope.manager)
        results.append(result)
    finally:
        write(ownership.group(record.agent_id), "cgroup.procs", record.pid)


def measure_orphans(child, ownership, record):
    env = os.environ | {AGENT_ENV: record.agent_id, TOKEN_ENV: record.token}
    with worker("/bin/sleep", "90", env=env) as token_only:
        ownership.store.remove(record.agent_id)
        try:
            wait_for(lambda: token_only.pid in request(child, "audit")["token_orphans"],
                     "token-only process not visible in /proc")
            audit = request(child, "audit")
            refusal = request(child, "stop", record.agent_id)
            audit.update(token_only_pid=token_only.pid, refusal=refusal,
                         token_only_cgroup=proc_evidence(token_only.pid).cgroup,
                         token_only_survived=token_only.poll() is None)
        finally:
            ownership.store.add(record)
    return audit


def reap_fixture_processes():
    """Reap tmux and workload orphans adopted by the stable experiment harness."""
    while True:
        try:
            if os.waitpid(-1, os.WNOHANG)[0] == 0:
                return False
        except ChildProcessError:
            return True


def stopped(stop, markers):
    def remaining():
        still_present = []
        for process in processes(stop.get("observed", [])):
            current = process_at(process.pid)
            if (current and current.start_ticks == process.start_ticks
                    and current.ppid == os.getpid() and current.state == "Z"):
                os.waitpid(current.pid, os.WNOHANG)
            if identity_alive(process):
                still_present.append(process.pid)
        return still_present

    try:
        wait_for(lambda: not remaining(), "original process identities still present")
    except TimeoutError:
        pass
    stop["remaining_proc_pids"] = remaining()
    stop["marker_acknowledgments"] = {name: (markers / name).exists()
                                      for name in ("graceful", "term")}
    last = stop["stages"][-1] if stop["stages"] else {}
    return (stop["controlled"] and last.get("stage") == "final_recheck"
            and not (last["members"] or last["live_seen"] or stop["remaining_proc_pids"])
            and all(stop["marker_acknowledgments"].values()))


def fixture_stop_used_cgroup_kill(stop, escape_pid):
    return any(stage["stage"] == "cgroup.kill" and escape_pid in stage["pids"]
               for stage in stop["stages"])


def experiment(scope, result):
    """Measure three-way ownership, descendant shutdown and recovery after SIGKILL."""
    set_subreaper()
    samples = result["responsiveness"] = [sample("baseline")]
    checks = result["checks"] = {}
    try:
        with TemporaryDirectory(prefix="vs3-", dir="/tmp") as directory:
            state = Path(directory)
            (state / "run-token").write_text(secrets.token_hex(8))
            ownership = Ownership(state)
            result["tmux_socket"] = str(state / f"tmux-{os.getuid()}" / ownership.run_token)
            try:
                exercise(scope, state, ownership, result, checks, samples)
            finally:
                ownership.tmux("kill-server", check=False)
    finally:
        # Error paths may still have agent processes. Scope kills them after this
        # function returns; the top-level finally below then reaps the orphans.
        samples.append(sample("after_stop"))
        checks["responsiveness_samples"] = all(not item["errors"] for item in samples)


def exercise(scope, state, ownership, result, checks, samples):
    scope.group("agent-normal", 64 * MIB)
    scope.group("agent-recovery", 64 * MIB)
    with daemon(state) as (child, startup):
        result["initial_daemon"] = startup
        launch = result["launch"] = request(child, "launch", "normal")
        record = ownership.store.records()["normal"]
        checks["isolated_launch"] = (len(launch["members"]) >= 4 and all(launch["checks"].values())
                                     and detached_with_ancestry(launch, record))
        measure_mismatches(child, ownership, scope, record, launch["members"],
                           result.setdefault("mismatches", []))
        checks["mismatches_measure_only"] = all(item["pass"] for item in result["mismatches"])
        orphans = result["orphan_probe"] = measure_orphans(child, ownership, record)
        member_pids = {member["pid"] for member in launch["members"]}
        checks["orphan_processes"] = (
            member_pids == set(orphans["cgroup_orphans"].get("agent-normal", []))
            and member_pids | {orphans["token_only_pid"]} == set(orphans["token_orphans"])
            and orphans["token_only_cgroup"] == relative_cgroup(scope.manager)
            and orphans["token_only_pid"] not in member_pids and orphans["token_only_survived"]
            and not orphans["refusal"]["controlled"] and not orphans["refusal"]["stages"]
        )
        stop = result["normal_stop"] = request(child, "stop", "normal")
        checks["normal_stop"] = (stopped(stop, state / "normal")
                                 and fixture_stop_used_cgroup_kill(stop, launch["detached_pid"]))
        ownership.store.add(record)
        try:
            stale = result["stale_row_probe"] = request(child, "audit")
            checks["orphan_db_row"] = stale["rows_without_process"] == ["normal"]
        finally:
            ownership.store.remove("normal")

        running = result["recovery_launch"] = request(child, "launch", "recovery")
        record = ownership.store.records()["recovery"]
        samples.append(sample("agent_running"))
        child.kill()
        result["killed_daemon_exit"] = child.wait(timeout=5)
        alive = group_members(scope.root / "agent-recovery")
        result["after_crash_members"] = [
            {"pid": pid, "start_ticks": evidence.process.start_ticks}
            for pid, evidence in sorted(alive.items())
        ]
        samples.append(sample("daemon_killed"))

    with daemon(state) as (restarted, startup):
        result["restarted_daemon"] = startup
        samples.append(sample("daemon_restarted"))
        stop = result["recovery_stop"] = request(restarted, "stop", "recovery")
        checks["crash_reidentified"] = (
            result["killed_daemon_exit"] == -signal.SIGKILL
            and startup["pid"] != result["initial_daemon"]["pid"]
            and startup["startup"]["recovered"] == ["recovery"]
            and {(member["pid"], member["start_ticks"]) for member in running["members"]}
            == {(proc.pid, proc.start_ticks) for proc in (item.process for item in alive.values())}
            == {(member["pid"], member["start_ticks"]) for member in stop["initial"]}
            and detached_with_ancestry(running, record)
        )
        checks["recovered_tree_stopped"] = (
            stopped(stop, state / "recovery")
            and fixture_stop_used_cgroup_kill(stop, running["detached_pid"])
        )
        result["final_audit"] = request(restarted, "audit")
        checks["no_orphans_after_stop"] = not any(result["final_audit"].values())


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--serve":
        serve(Path(sys.argv[2]))
    else:
        try:
            exit_code = run_experiment(experiment, needs_tmux=True)
        finally:
            wait_for(reap_fixture_processes, "fixture children still running after cleanup")
        sys.exit(exit_code)
