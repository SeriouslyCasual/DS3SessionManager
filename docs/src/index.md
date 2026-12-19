<div class="hero">
<p class="kicker">Peer-to-peer networking research</p>
<h1>Real-Time Network Telemetry and Connection Quality in Dark Souls III</h1>
<div class="rule"></div>
<p class="lede">How can real-time network telemetry be used to analyze, and potentially improve, connection quality in Dark Souls III?</p>
<span class="badge"><i></i>Research complete · December 2026</span>
</div>

<div class="cards">
<a class="card card-primary" href="results.html">
<span class="card-kicker">Findings</span>
<span class="card-title">Results at a glance</span>
<span class="card-text">Eight experiments: measurement accuracy, Steam's relays, latency over the physical limit, alternative routes, and the tool's own cost.</span>
</a>
<a class="card" href="how-it-works.html">
<span class="card-kicker">The tool</span>
<span class="card-title">How it works</span>
<span class="card-text">What ds3sm reads, how each number is made, and how accurate it is.</span>
</a>
<a class="card" href="roadmap.html">
<span class="card-kicker">Plan</span>
<span class="card-title">Research roadmap</span>
<span class="card-text">Project phases, research questions and experiments, all complete.</span>
</a>
<a class="card" href="research/summary.html">
<span class="card-kicker">Background</span>
<span class="card-title">Research summary</span>
<span class="card-text">The literature, the Steam networking architecture and existing tools.</span>
</a>
</div>

<figure class="fig">
<picture><source media="(max-width: 760px)" srcset="figures/paths-narrow.svg"><img src="figures/paths.svg" alt="Diagram of two pairs of players. Short path over a mobile hotspot: direct 46 ms, relayed 134 ms. Path of about 11,000 km: relayed 185 to 187 ms, direct 201 to 205 ms."></picture>
<figcaption>A relay added 88 ms on the short path, and was faster than every direct path observed on the long one. Details are in <a href="experiments/e4.html">E4</a>.</figcaption>
</figure>

## What the research found

<div class="ledger">
<div><b>0.04 ms</b><span><strong>The measurements are accurate.</strong> Against packet captures, ds3sm's round-trip time differed by a median of at most 0.04 ms on every path tested.</span></div>
<div><b>18 of 25</b><span><strong>Steam relays often, and does not always say so.</strong> In one 49-minute online run, 18 of 25 peers were relayed, and Steam's relay flag marked only one of them. The share varies widely between runs.</span></div>
<div><b>+88 ms</b><span><strong>A relay is not always slower.</strong> It added 88 ms on a short path, but was faster than every direct path observed on a path of about 11,000 km.</span></div>
<div><b>2.05×</b><span><strong>Real connections take about twice the physical minimum.</strong> Over 19 home connections, the lowest ping was a median of 2.05 times the speed-of-light-in-fiber bound.</span></div>
<div><b>1 of 4</b><span><strong>A VPN rarely helps.</strong> An exit beat Steam's route on one of four tested pairs, by about 10 ms.</span></div>
<div><b>&lt; 1%</b><span><strong>The measurement is light.</strong> It used under 1% of one CPU core in the research build.</span></div>
</div>

See [Results at a glance](results.md) for every experiment.

## About the project

Dark Souls III connects players directly, peer to peer, through Steam's networking layer, which falls back to Valve's relay servers when a direct path can't be made. Players from different continents regularly share a session, so geography, Internet routing and NAT traversal all shape how responsive an encounter feels.

The project built a measurement tool, ds3sm, and used it to measure those connections in real time:
- who a player is connected to;
- whether each path is direct or relayed;
- round-trip time, jitter and loss;
- how observed latency compares with the physical limit set by distance.

<figure class="fig">
<a href="figures/app-session.png"><img src="figures/app-session.png" alt="The ds3sm window on its Session page: four players with place, ping and path, two of them through a Steam relay."></a>
<figcaption>The tool's Session page. The players shown are invented.</figcaption>
</figure>

Controlled experiments then tested the accuracy of these measurements, compared direct and relayed paths, and evaluated whether connection quality can be improved.

## Status

| Phase | Status |
|---|---|
| Literature review, Steam P2P architecture, existing tools | ✓ Complete |
| Measurement tool | ✓ Complete |
| Experiments and analysis (E1–E8) | ✓ Complete |

Since the research, ds3sm has become a window program for players. It can read the game (character names, levels, equipment), leave a session or refresh the game's block list, keep blocked players out with Windows Firewall rules, keep a player history, check your own connection, and show an optional overlay. [How it works](how-it-works.md) has the outline.

**Download.** The first public beta for Windows is on the [release page](https://github.com/SeriouslyCasual/DS3SessionManager/releases/tag/v0.1.0-beta.2); the [README](https://github.com/SeriouslyCasual/DS3SessionManager#readme) has the requirements and the [user guide](https://github.com/SeriouslyCasual/DS3SessionManager/blob/main/guides/user-guide.md) the steps.

The measurement tool itself is open source: [github.com/SeriouslyCasual/DS3SessionManager](https://github.com/SeriouslyCasual/DS3SessionManager).
