"""Submissions, replanning, and contribution history."""

from ._source import ddl_group, read_sql

REPLAN_PROPOSAL_STATUSES = ("PENDING", "APPROVED", "REJECTED", "SUPERSEDED")
REPLAN_PROPOSALS_TABLE = read_sql("base/collaboration/04-replan_proposals.table.sql")
REPLAN_PROPOSALS_INDEX = read_sql("base/collaboration/04-replan_proposals.index.sql")
DDL = ddl_group("collaboration")
