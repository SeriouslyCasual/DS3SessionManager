# Progress reports

Formal progress reports for the project, newest first.

## Progress Report 2, November 16, 2026

**[Download the PDF](progress-report-2.pdf)** (3 pages)

- Experiments **E1–E3 are complete**: what a second process can observe, validation against packet captures, and behaviour under injected delay and loss.
- Against packet captures, the tool found every connectivity check and its round-trip time agreed within about 0.03 ms.
- Added in this period: relay detection, a jitter estimate and support for Steam's TCP fallback. See [E1](../experiments/e1.md), [E2](../experiments/e2.md) and [E3](../experiments/e3.md).

## Progress Report 1, November 13, 2026

**[Download the PDF](progress-report-1.pdf)** (3 pages)

- The **literature review**, the **Steam peer-to-peer architecture study** and the **examination of existing tools** are complete. The key takeaways are summarised on the [research summary](../research/summary.md) page.
- The measurement approach is set. Steam's own connectivity checks are timed at the operating-system level to measure round-trip time, jitter and loss per peer. Each connection is compared with the speed-of-light limit for its distance.
- The experiment plan covers measurement accuracy, direct vs. relayed paths, geographic latency inflation, and alternative routes. See the [research roadmap](../roadmap.md).
