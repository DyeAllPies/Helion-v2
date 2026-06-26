# Deferred Enhancements — Index

This folder used to hold the running backlog of items identified mid-slice
during feature work but consciously left out of the active implementation.
The backlog has been moved to [GitHub Issues](https://github.com/DyeAllPies/Helion-v2/issues),
labeled `deferred`, with priority labels `P1`/`P2`/`P3`. File new deferred
items there going forward instead of adding numbered docs to this folder.

## Backlog (moved to GitHub Issues)

| # | Item | From | Priority | Issue |
|---|------|------|----------|-------|
| 01 | Workflow parameters and templating | feature 01 | P3 | [#1](https://github.com/DyeAllPies/Helion-v2/issues/1) |
| 02 | Workflow re-run from failed step | feature 01 | P2 | [#2](https://github.com/DyeAllPies/Helion-v2/issues/2) |
| 03 | Permanent failure classification | feature 02 | P2 | [#3](https://github.com/DyeAllPies/Helion-v2/issues/3) |
| 04 | Resource overcommit | feature 03 | P3 | [#4](https://github.com/DyeAllPies/Helion-v2/issues/4) |
| 05 | Affinity / anti-affinity scheduling | feature 03 | P3 | [#5](https://github.com/DyeAllPies/Helion-v2/issues/5) |
| 06 | Mutable priority after submission | feature 05 | P2 | [#6](https://github.com/DyeAllPies/Helion-v2/issues/6) |
| 07 | Per-user priority limits | feature 05 | P3 | [#7](https://github.com/DyeAllPies/Helion-v2/issues/7) |
| 08 | Starvation reserve percentage | feature 05 | P3 | [#8](https://github.com/DyeAllPies/Helion-v2/issues/8) |
| 09 | Webhook registration and delivery | feature 06 | P1 | [#9](https://github.com/DyeAllPies/Helion-v2/issues/9) |
| 10 | Event-driven DAG evaluation | feature 06 | P1 | [#10](https://github.com/DyeAllPies/Helion-v2/issues/10) |
| 11 | OpenTelemetry distributed tracing | feature 07 | P3 | [#11](https://github.com/DyeAllPies/Helion-v2/issues/11) |
| 12 | Per-job resource utilisation tracking | feature 07 | P3 | [#12](https://github.com/DyeAllPies/Helion-v2/issues/12) |
| 13 | Alerting rules and SLO definitions | feature 07 | P3 | [#13](https://github.com/DyeAllPies/Helion-v2/issues/13) |
| 14 | Grafana dashboard templates | feature 07 | P3 | [#14](https://github.com/DyeAllPies/Helion-v2/issues/14) |
| 15 | Coordinator-side in-use resource tracking | feature 10 | P2 | [#15](https://github.com/DyeAllPies/Helion-v2/issues/15) |
| 16 | Hardware attestation of node labels | feature 10 | P3 | [#16](https://github.com/DyeAllPies/Helion-v2/issues/16) |
| 17 | Registry lineage enforcement | feature 10 (audit 2026-04-14-01, M3/M4) | P3 | [#17](https://github.com/DyeAllPies/Helion-v2/issues/17) |
| 18 | Registry indexed listing | feature 10 (audit 2026-04-14-01, L1) | P3 | [#18](https://github.com/DyeAllPies/Helion-v2/issues/18) |
| 19 | Registry integration test | feature 10 (audit 2026-04-14-01, L3) | P3 | [#19](https://github.com/DyeAllPies/Helion-v2/issues/19) |
| 20 | Rust runtime parity for inference services | feature 17 | P2 | [#20](https://github.com/DyeAllPies/Helion-v2/issues/20) |
| 21 | Service jobs in workflow specs | feature 17 (audit 2026-04-14-02, M1) | P3 | [#21](https://github.com/DyeAllPies/Helion-v2/issues/21) |
| 22 | Rate-limit ReportServiceEvent | feature 17 (audit 2026-04-14-02, L1) | P3 | [#22](https://github.com/DyeAllPies/Helion-v2/issues/22) |
| 23 | Service integration e2e test | feature 17 (audit 2026-04-14-02, T1) | P3 | [#23](https://github.com/DyeAllPies/Helion-v2/issues/23) |
| ~~24~~ | ~~ML Pipelines DAG view~~ — **Implemented**; see [`implemented/24-ml-pipelines-dag-view.md`](./implemented/24-ml-pipelines-dag-view.md) | feature 18 | — | — |
| 25 | Dataset upload-via-browser modal | feature 18 | P3 | [#24](https://github.com/DyeAllPies/Helion-v2/issues/24) |
| 26 | Pipelines view event integration (resolve_failed + unschedulable) | feature 18 | P3 | [#25](https://github.com/DyeAllPies/Helion-v2/issues/25) |
| 27 | Pipelines filter — workflows that produced a registered model | feature 18 | P3 | [#26](https://github.com/DyeAllPies/Helion-v2/issues/26) |
| 28 | Key-level ACL on secrets | feature 26 | P3 | [#27](https://github.com/DyeAllPies/Helion-v2/issues/27) |
| 29 | GPU time-series (sample-per-minute rollup) | feature 28 | P3 | [#28](https://github.com/DyeAllPies/Helion-v2/issues/28) |
| 30 | Federated analytics across clusters | feature 28 | P3 | [#29](https://github.com/DyeAllPies/Helion-v2/issues/29) |
| 31 | Alerting on analytics thresholds | feature 28 | P3 | [#30](https://github.com/DyeAllPies/Helion-v2/issues/30) |
| 32 | Cost attribution | feature 28 | P3 | [#31](https://github.com/DyeAllPies/Helion-v2/issues/31) |

> **GPU / accelerator resources:** moved to [feature 10 step 5](../10-minimal-ml-pipeline.md) — GPU as a first-class resource. The pointer is retained so older commits and audits still resolve.
