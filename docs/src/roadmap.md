<p class="kicker">Plan</p>

# Research roadmap

**Status: complete.** All phases and all eight experiments finished in December 2026. The findings are summarised in [Results at a glance](results.md).

## Phases

| Phase | Window | Status |
|---|---|---|
| Literature review, Steam P2P architecture, existing tools | Oct 9 – Oct 22 | ✓ complete |
| Prototype: session detection, peer identification, basic telemetry | Oct 23 – Nov 5 | ✓ complete, validated live (E1) |
| Extended telemetry, geographic analysis, visualization, initial testing | Nov 6 – Nov 19 | ✓ complete (E2, E3) |
| Controlled experiments and routing analysis | Nov 20 – Dec 4 | ✓ complete (E4–E8) |

No live testing was possible while the game's servers were down (October 30 – November 11).

## Research questions and experiments

| # | Question | Outcome |
|---|---|---|
| E1 | What can a third-party tool observe about Dark Souls III P2P sessions: identities, direct vs. relayed paths, endpoints? | ✓ [Sessions are visible from a second process; all P2P traffic goes through the Steam client](experiments/e1.md) |
| E2 | How accurate is operating-system-level RTT measurement? How reliable is identifying Steam's connectivity checks by packet size? | ✓ [Precision and recall 1.0; RTT within about 0.03 ms of a capture](experiments/e2.md) |
| E3 | Does measured RTT track artificially injected delay and loss? At what point does the game drop a session? | ✓ [Tracks both; Steam fails over to a relay or TCP before the game drops](experiments/e3.md) |
| E4 | Why and when does Steam relay a connection? What does it cost in latency, jitter and loss compared with a direct path? | ✓ [18 of 25 peers relayed in one online run; +88 ms on a short path, no penalty on a long one](experiments/e4.md) |
| E5 | How far above the speed-of-light-in-fiber bound are real peer RTTs? | ✓ [Median 2.05 times, more on short paths](experiments/e5.md) |
| E6 | Can an alternative route (VPN exit) improve a specific peer path? | ✓ [Once in four tested pairs, by about 10 ms](experiments/e6.md) |
| E7 | How effective are connection-management actions, and what do they cost? | ✓ [A firewall rule ends a session but does not keep a player out](experiments/e7.md) |
| E8 | What is the measurement tool's own overhead? | ✓ [Under 1% of one CPU core](experiments/e8.md) |

## Measurement-method research

- ✓ Validate packet-size identification of STUN connectivity checks against packet captures (E2: precision and recall 1.0).
- ✓ Pair requests and responses exactly by STUN transaction ID (Steam uses classic RFC 3489 STUN). Live, ds3sm reads each check's transaction ID through Windows Packet Monitor and pairs exactly; without it, it falls back to the newest outstanding request, which recovers from lost replies.
- ✓ Behaviour under injected delay and loss: RTT, loss and jitter checked against the injected values, the RTT limit of size-based pairing above the check interval, and telemetry over Steam's TCP fallback (E3).
- ✓ Jitter from the other player's 12 Hz game stream (RFC 3550), validated against captures within 0.007 ms, including at long distance.
- ✓ A route-anomaly indicator: network labels (`vpn`, `dc/vpn`, `sat`, `shared`), an inflated-ping flag (`infl+`) and a ping-based distance limit.

## Possible future work

- A graphical interface with a simple main view and a separate technical view.
- Ready-to-run downloads.
- Memory-mapping the location databases, which would remove most of the tool's memory use (E8).
- Running the tool on both ends of more sessions, to compare what each player experiences.
- Elden Ring, which most likely uses Steam's newer networking interface and would rely on Steam's own ping figures.
