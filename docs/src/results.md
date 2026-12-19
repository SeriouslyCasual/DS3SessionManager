<p class="kicker">Findings</p>

# Results at a glance

The research is complete. Eight experiments (E1–E8) tested what a third-party tool can observe about Dark Souls III peer-to-peer (P2P) sessions, how accurate those measurements are, what Steam's relays cost, and whether a connection can be improved. Each row links to the experiment's page, which gives the protocol, the full results and the limits.

## Main findings

<div class="ledger">
<div><b>0.04 ms</b><span><strong>Accuracy.</strong> Largest median difference between ds3sm's round-trip time (RTT) and a packet capture, on every path tested.</span></div>
<div><b>18 of 25</b><span><strong>Relays.</strong> Peers relayed by Steam in one 49-minute online run; Steam's own relay flag marked only 1 of them. The share varies widely between runs.</span></div>
<div><b>2.05×</b><span><strong>Distance.</strong> Median lowest RTT over the speed-of-light-in-fiber bound, for 19 home connections.</span></div>
<div><b>&lt; 1%</b><span><strong>Cost.</strong> Share of one CPU core used by ds3sm's measurement, in the research build.</span></div>
</div>

## Experiment by experiment

| # | Question | Answer | Key numbers |
|---|---|---|---|
| [E1](experiments/e1.md) | What can a third-party tool observe? | Who is connected, the connection state, Steam's relay flag, and the timing of every packet. All P2P traffic is sent by the Steam client, not the game. | Direct LAN RTT 0.31 ms (median); forced relay 22.2 ms |
| [E2](experiments/e2.md) | How accurate is the measurement? | Steam's connectivity checks are found by size with no errors, and the RTT matches a packet capture. | Precision and recall 1.0; RTT within +0.029 to +0.036 ms (medians) |
| [E3](experiments/e3.md) | Does it track injected delay and loss? When does a session drop? | RTT, loss and jitter track the injected values. Steam moves an impaired session to a relay or to a TCP fallback before the game drops it. | Loss matched the capture within 0.1 percentage points |
| [E4](experiments/e4.md) | How often does Steam relay, and what does a relay cost? | In one online run, most peers were relayed, and Steam's flag missed almost all of them. A relay can cost a lot on a short path and nothing on a long one. | 18 of 25 peers relayed (one run; the share varies); +88 ms on a short path; no penalty on a path of about 11,000 km |
| [E5](experiments/e5.md) | How far above the physical limit are real RTTs? | About twice the fiber bound, more on short paths. | Median 2.05 (interquartile range 1.81–2.41), 19 peers |
| [E6](experiments/e6.md) | Can a VPN exit give a better route? | Rarely. One exit beat Steam's route, on one of four tested pairs. | About −10 ms at best; +5 to +173 ms otherwise |
| [E7](experiments/e7.md) | How effective is network-level connection control? | A firewall rule ended a session, but did not keep the player out; ds3sm's block enforcement now follows each new path. | Session ended 17 s after the rule; re-joined at once |
| [E8](experiments/e8.md) | What does the tool itself cost? | Under 1% of one core and no measurable system-wide load. | 0.30–0.78% of one core; 177 MB working set (before the databases were memory-mapped) |

## What this means for players

- **The ping is trustworthy.** Measured from Steam's own connectivity checks, it matched packet captures to within a few hundredths of a millisecond, on direct and relayed paths and at long distance.
- **"Relayed" is common, and Steam does not always say so.** ds3sm combines four signs of a relay instead of relying on Steam's flag.
- **A relay is not always slower.** Whether it helps or hurts depends on where the relay site lies relative to both players.
- **A VPN rarely helps.** In most tests it added a detour, and Steam then picked a relay near the VPN exit.
- **The tool's main value is information:** showing the real path, its cost and the other player's rough region, at almost no cost to the PC.

## Limits

- Apart from one session with the tool on both ends, all measurements come from one vantage point. Most controlled tests use one home network.
- The wide-area comparisons cover four paths, so relay costs elsewhere depend on where the relay sites lie.
- The relay share comes from one online run. It describes that run, not Steam in general, and it varies widely between runs and dates.
- IP geolocation is city-level at best. VPN, datacenter and satellite addresses show the network's location, not the player's; ds3sm labels the ones it recognises.
