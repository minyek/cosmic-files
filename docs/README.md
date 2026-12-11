# Project documentation

- [Main integration and release delivery](reports/2026-10-02-main-delivery.md)
- [Local build and installation](guides/local-build-and-install.md)
- [Background work and acceptance facts](memory/background-work-and-acceptance.md)
- [Upstream contributions](memory/upstream-contributions.md)
- [Completed local-improvement acceptance](reports/2026-10-02-acceptance-closure.md)
- [Independent closure review](reports/2026-10-02-closure-review.md)
- [History rebuild: spec](archive/history-rebuild/history-rebuild-spec.md), [plan](archive/history-rebuild/history-rebuild-plan.md) and [commit map](archive/history-rebuild/history-rebuild-map.md), with its inventory and checkers
- [Copy and move item errors: spec](archive/copy-move-item-errors/copy-move-item-errors-spec.md) and [plan](archive/copy-move-item-errors/copy-move-item-errors-plan.md)

Keep active requirements and plans in `requirements/` and `plans/`. Move them
under `archive/<topic>/` when their acceptance is complete; preserve filenames
and update relative links. Completed local-improvement plans and requirements
are in [archive/local-improvements/](archive/local-improvements/).

Keep decision rationale in `decisions/`, durable facts in `memory/`, evidence
and historical reviews in `reports/`, and instructions in `guides/` or
`runbooks/`. Historical reports describe their recorded source; their older
pending verdicts are superseded only by an explicit later acceptance report.
