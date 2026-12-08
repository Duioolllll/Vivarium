"""Unit tests for the read-only ownership decision and Linux stat parsing."""
from dataclasses import replace
import unittest

from .ownership import Agent, Pane, ProcEvidence, Process, ownership_checks, parse_stat


class StatTests(unittest.TestCase):
    def test_comm_with_spaces_and_parentheses(self):
        comm = "worker (io) ) R (x)"
        fields = ["S", "24", "25", "26", *(str(n) for n in range(7, 22)), "12345", "900"]
        self.assertEqual(parse_stat(f"42 ({comm}) {' '.join(fields)}\n"),
                         Process(42, comm, "S", 24, 25, 26, 12345))

    def test_short_or_malformed_stat(self):
        for stat in ("42 worker S 1", "42 (worker) S 1", "42 (worker S 1"):
            with self.subTest(stat=stat), self.assertRaises(ValueError):
                parse_stat(stat)


class OwnershipTests(unittest.TestCase):
    def setUp(self):
        self.agent = Agent("a", "owned", "$0", "%0", 42, 630, "/scope/agent-a", 21, "boot")
        self.pane = Pane("a", "owned", "$0", "%0", 42)
        self.anchor = ProcEvidence(Process(42, "sh", "S", 10, 42, 42, 630), self.agent.cgroup)
        detached = ProcEvidence(Process(51, "sleep", "S", 42, 50, 50, 640), self.agent.cgroup)
        self.members = {42: self.anchor, 51: detached}

    def checks(self, **overrides):
        arguments = dict(record=self.agent, pane=self.pane, anchor=self.anchor,
                         members=self.members, boot_id="boot", inode=21)
        return ownership_checks(**(arguments | overrides))

    def test_three_sources_match_including_detached_descendant(self):
        self.assertTrue(all(self.checks().values()))

    def test_missing_record_or_pane(self):
        self.assertFalse(self.checks(record=None)["sqlite"])
        self.assertFalse(self.checks(pane=None)["tmux"])

    def test_tmux_mismatches(self):
        for field, value in (("token", "foreign"), ("agent_id", "b"), ("pid", 43),
                             ("pane_id", "%1"), ("session_id", "$1")):
            with self.subTest(field=field):
                self.assertFalse(self.checks(pane=replace(self.pane, **{field: value}))["tmux"])

    def test_stale_identity_or_boot(self):
        self.assertFalse(self.checks(record=replace(self.agent, start_ticks=629))["proc_identity"])
        self.assertFalse(self.checks(boot_id="other")["proc_identity"])

    def test_wrong_cgroup_or_replaced_directory(self):
        self.assertFalse(self.checks(anchor=replace(self.anchor, cgroup="/other"))["proc_cgroup"])
        self.assertFalse(self.checks(inode=22)["proc_cgroup"])
        self.assertFalse(self.checks(members={})["proc_cgroup"])

    def test_foreign_member_or_ancestry_cycle(self):
        for parent in (10, 51):
            with self.subTest(parent=parent):
                detached = self.members[51]
                foreign = replace(detached, process=replace(detached.process, ppid=parent))
                checks = self.checks(members=self.members | {51: foreign})
                self.assertFalse(checks["proc_ancestry"])
