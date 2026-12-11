"""SP-4: supervisor status file survives daemon death; restarted daemon reaps it.

Scenario A (workload `sleep`): kill toy daemon (SIGKILL) mid-run -> supervisor +
workload continue; workload exits; status file complete; a restarted daemon
(startup sweep) finds, reports and removes it. Also records who becomes the
supervisor's parent after daemon death.
Scenario B: `daemon reap` subcommand reads + removes a completed status file.
Optional: daemon launched under a vvtest-* transient scope (systemd-run --scope)
to show the workload cgroup ownership survives daemon death.
"""
import json
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import (  # noqa: E402
    CLIENT, DAEMON, WORKLOAD, Checker, Daemon,
    children_of, find_supervisors, pid_alive, proc_cgroup, read_proc_ppid,
    wait_pid_gone,
)

ck = Checker()
WORK = sys.argv[1] if len(sys.argv) > 1 else "/tmp/opencode/vvds-sp4-work"
os.makedirs(WORK, exist_ok=True)
boot_id = open("/proc/sys/kernel/random/boot_id").read().strip()

sup_pid = None
workload_pid = None
status_dir_ref = None


def status_files(dirpath):
    try:
        return sorted(
            os.path.join(dirpath, f) for f in os.listdir(dirpath) if f.endswith(".json")
        )
    except OSError:
        return []


def find_run_supervisor(daemon_pid):
    for pid, ppid in find_supervisors():
        if ppid == daemon_pid:
            return pid
    return None


try:
    # ---------- Scenario A ----------
    d = Daemon("sp4a")
    status_dir_ref = d.status_dir
    out_f = open(os.path.join(WORK, "a.out"), "wb")
    err_f = open(os.path.join(WORK, "a.err"), "wb")
    client = subprocess.Popen(
        [CLIENT, "stdio", d.sock, "--", WORKLOAD, "sleep", "6"],
        stdin=subprocess.DEVNULL, stdout=out_f, stderr=err_f,
    )
    for _ in range(100):
        sup_pid = find_run_supervisor(d.proc.pid)
        if sup_pid:
            break
        time.sleep(0.1)
    ck.check("sp4a.supervisor-found", sup_pid is not None, f"sup={sup_pid}")
    kids = children_of(sup_pid) if sup_pid else []
    workload_pid = kids[0] if kids else None
    ck.check("sp4a.workload-is-sup-child", workload_pid is not None,
             f"workload={workload_pid} ppid={read_proc_ppid(workload_pid) if workload_pid else None}")
    print(f"[sp4a] before kill: sup={sup_pid} ppid={read_proc_ppid(sup_pid)} "
          f"workload={workload_pid} ppid={read_proc_ppid(workload_pid)}", flush=True)
    print(f"[sp4a] sup cgroup: {proc_cgroup(sup_pid)}", flush=True)

    d.kill9()  # SIGKILL the toy daemon mid-run
    time.sleep(1.0)
    new_ppid = read_proc_ppid(sup_pid) if sup_pid and pid_alive(sup_pid) else None
    ck.check("sp4a.supervisor-survives-daemon-kill", bool(sup_pid and pid_alive(sup_pid)),
             f"sup_alive={pid_alive(sup_pid) if sup_pid else None}")
    ck.check("sp4a.supervisor-reparented", new_ppid is not None and new_ppid != d.proc.pid,
             f"new_ppid={new_ppid} (was daemon pid={d.proc.pid}); nearest subreaper or PID 1")
    ck.check("sp4a.workload-still-sup-child",
             bool(workload_pid and pid_alive(workload_pid) and read_proc_ppid(workload_pid) == sup_pid),
             f"workload_alive={pid_alive(workload_pid) if workload_pid else None}")
    print(f"[sp4a] after daemon SIGKILL: sup ppid={new_ppid} workload ppid="
          f"{read_proc_ppid(workload_pid) if workload_pid and pid_alive(workload_pid) else None}", flush=True)

    sup_gone = wait_pid_gone(sup_pid, timeout=20) if sup_pid else False
    ck.check("sp4a.supervisor-exits-after-workload", sup_gone, f"gone={sup_gone}")
    crc = client.wait(timeout=20)
    print(f"[sp4a] original client rc={crc} (daemon socket died mid-run; client exit 75 expected)", flush=True)
    ck.check("sp4a.client-saw-daemon-loss-75", crc == 75, f"rc={crc}")

    files = status_files(d.status_dir)
    st = None
    if files:
        try:
            st = json.load(open(files[0]))
        except Exception as e:
            print(f"[sp4a] status parse error: {e}", flush=True)
    ck.check("sp4a.status-file-complete", st is not None and st.get("exit_code") == 0
             and st.get("signal") is None and st.get("supervisor_pid") == sup_pid
             and st.get("workload_pid") == workload_pid
             and (st.get("start_ticks") or 0) > 0
             and st.get("boot_id") == boot_id
             and (st.get("ended_at") or 0) > 0,
             f"status={st!r}")
    a_status_path = files[0] if files else None

    # Restarted daemon (same status dir) must find + reap it at startup sweep.
    d2 = Daemon("sp4a2", status_dir=d.status_dir)
    time.sleep(0.5)
    log2 = d2.log()
    ck.check("sp4a.restart-sweep-reaped",
             "REAPED_ON_START" in log2 and (a_status_path is None or not os.path.exists(a_status_path)),
             f"sweep_line={[l for l in log2.splitlines() if 'REAPED' in l][:2]}")
    d2.cleanup()
    d.cleanup()

    # ---------- Scenario B: reap subcommand ----------
    d = Daemon("sp4b")
    r = subprocess.run(
        [CLIENT, "stdio", d.sock, "--", WORKLOAD, "exit", "7"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30,
    )
    files = status_files(d.status_dir)
    ck.check("sp4b.status-left-for-reap", r.returncode == 7 and len(files) == 1,
             f"rc={r.returncode} files={files}")
    d.kill9()
    r2 = subprocess.run([DAEMON, "reap", d.status_dir], capture_output=True, text=True, timeout=30)
    ck.check("sp4b.reap-subcommand",
             "REAPED" in r2.stdout and "\"exit_code\":7" in r2.stdout
             and status_files(d.status_dir) == [],
             f"out={r2.stdout.strip()[:200]!r}")
    d.cleanup()

    # ---------- Optional: vvtest transient scope survives daemon death ----------
    unit = "vvtest-ds-sp4.scope"
    probe = subprocess.run(["systemctl", "--user", "is-system-running"],
                           capture_output=True, text=True, timeout=20)
    if probe.returncode != 0 and "running" not in (probe.stdout + probe.stderr):
        ck.skip("sp4.scope-survives", f"no user manager: rc={probe.returncode} {probe.stdout!r}{probe.stderr!r}")
    else:
        d3 = None
        sup3 = None
        try:
            # systemd-run --user cannot find the user bus from a private
            # XDG_RUNTIME_DIR on this host (verified; symlink does not help), so
            # this one optional scenario uses the real runtime dir for bus
            # access only. The toy daemon's socket/status stay in its vvtest-*
            # dir via explicit paths and it never reads XDG config/state.
            real_rt = os.environ.get("XDG_RUNTIME_DIR", "/run/user/1000")
            d3 = Daemon("sp4scope", prefix_cmd=[
                "systemd-run", "--user", "--scope", "--quiet", "--collect",
                f"--unit={unit}", "-p", "MemoryMax=512M",
            ], env_override={"XDG_RUNTIME_DIR": real_rt})
            out_f = open(os.path.join(WORK, "c.out"), "wb")
            err_f = open(os.path.join(WORK, "c.err"), "wb")
            client = subprocess.Popen(
                [CLIENT, "stdio", d3.sock, "--", WORKLOAD, "sleep", "5"],
                stdin=subprocess.DEVNULL, stdout=out_f, stderr=err_f,
            )
            for _ in range(100):
                sup3 = find_run_supervisor(d3.proc.pid)
                if sup3:
                    break
                time.sleep(0.1)
            cg_before = proc_cgroup(sup3) if sup3 else ""
            d3.kill9()
            time.sleep(1.0)
            cg_after = proc_cgroup(sup3) if sup3 and pid_alive(sup3) else ""
            ck.check("sp4.scope-survives-daemon-death",
                     bool(sup3 and unit in cg_before and unit in cg_after),
                     f"sup={sup3} cgroup_before={cg_before!r} after={cg_after!r}")
            wait_pid_gone(sup3, timeout=20) if sup3 else None
            client.wait(timeout=20)
            time.sleep(1.0)
            u = subprocess.run(["systemctl", "--user", "show", "-p", "ActiveState",
                                "--value", unit], capture_output=True, text=True, timeout=20)
            print(f"[sp4] unit {unit} state after workload exit: {u.stdout.strip()!r} {u.stderr.strip()!r}", flush=True)
            if "active" in u.stdout:
                subprocess.run(["systemctl", "--user", "stop", unit],
                               capture_output=True, timeout=20)
            globals()["scope_unit"] = unit
        except Exception as e:
            ck.skip("sp4.scope-survives", f"scope attempt failed: {e!r}")
        finally:
            if d3:
                d3.cleanup()
            subprocess.run(["systemctl", "--user", "stop", unit],
                           capture_output=True, timeout=20)
finally:
    print("--- leftover supervisors:", find_supervisors(), flush=True)
sys.exit(ck.summary())
