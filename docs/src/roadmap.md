# Research roadmap

**Final report: December 14, 2026. Website: December 21, 2026.**

| Key | Meaning |
|---|---|
| ✅ | done |
| 🔨 | in progress |
| 📋 | planned |

## Phases

| Phase | Window | Status |
|---|---|---|
| Literature review, Steam P2P architecture, existing tools | Oct 9 – Oct 22 | ✅ complete |
| Prototype: session detection, peer identification, basic telemetry | Oct 23 – Nov 5 | ✅ validated live (E1) |
| Extended telemetry, geographic analysis, visualization, initial testing | Nov 6 – Nov 19 | ✅ complete |
| Controlled experiments and routing analysis | Nov 20 – Dec 4 | ✅ complete |

## Research questions and experiments

| # | Question | Status |
|---|---|---|
| E1 | What can a third-party tool observe about Dark Souls III P2P sessions: identities, direct vs. relayed paths, endpoints? | ✅ [protocol and outcomes](experiments/e1.md) |
| E2 | How accurate is operating-system-level RTT measurement? How reliable is identifying Steam's connectivity checks by packet size? | ✅ [protocol and outcomes](experiments/e2.md) |
| E3 | Does measured RTT track artificially injected delay and loss? At what point does the game drop a session? | ✅ [protocol and outcomes](experiments/e3.md) |
| E4 | **Why and when does Steam relay a connection? Can relaying be forced? What does it cost in latency, jitter and loss compared with a direct path?** | ✅ done; outcomes in the final report |
| E5 | How far above the speed-of-light-in-fiber bound are real peer RTTs? | ✅ done; outcomes in the final report |
| E6 | Can an alternative route (VPN exit) improve a specific peer path? | ✅ done; outcomes in the final report |
| E7 | How effective are connection-management actions, and what do they cost? | ✅ done; outcomes in the final report |
| E8 | What is the measurement tool's own overhead? | ✅ done; outcomes in the final report |

## Measurement-method research

- ✅ Validate packet-size identification of STUN connectivity checks against packet captures (E2: precision and recall 1.0).
- ✅ Pair requests and responses exactly by STUN transaction ID in captures (Steam uses classic RFC 3489 STUN). Live, ds3sm now reads each check's transaction ID through Windows Packet Monitor and pairs exactly; without it, it falls back to the newest outstanding request, which recovers from lost replies.
- ✅ Behaviour under injected delay and loss: RTT, loss and jitter checked against the injected values, the RTT limit above the check interval, and telemetry over Steam's TCP fallback (E3).
- Better estimators: TCP-style smoothed RTT and RTT variance (RFC 6298), and percentile summaries.
- Higher-rate RTT and loss from gameplay traffic, if acknowledgements or sequence numbers can be identified.
- ✅ A route-anomaly indicator: observed RTT compared with distance-based expectations and network ownership data, to flag likely VPN or unusual routing (built: network tags, inflated-ping flag, ping-based distance cap).
