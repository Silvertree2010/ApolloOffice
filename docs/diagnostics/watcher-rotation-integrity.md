# Watcher outbox rotation integrity

F04: the previous rotation predicate checked only id, author, state and updated. A trigger or concurrent payload replacement could satisfy that predicate despite changing body, source HEAD or other immutable identity. Bind rotation to the complete observed row before and after UPDATE in one immediate transaction; preserve monotonic timestamp, terminal-state rejection and uncertain reconciliation without requiring a live PR. Tests cover stale identity and injected mutations of body and HEAD, including rollback. Static analysis only; CI pending. No claim of remote atomicity or prevention of ABA. This independent draft avoids editing AGENTS.md or the canonical roadmap while #249 is pending; fold the evidence into them after integration.

CI 46176572835: Windows 141076529613 succeeded; Ubuntu 141076529828 failed Rustfmt only (three hunks in db.rs and wk.rs). Apply exact formatter output; no semantic changes. Local Rust toolchain unavailable; require fresh official CI.

CI 46177352844: Ubuntu and Windows passed on previous base. Refresh onto main 76dac9bb496f7de05a9c9fd43925b6aa8878ebfa and require fresh validation of combined tree before merge.
