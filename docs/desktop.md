# Ballast Desktop

Ballast Desktop is a native Rust app built with [Rune](https://github.com/anomalyco/rune). Use it to follow paper trades, inspect the data behind each decision and compare strategies. **Portfolio** combines the two primary accounts. Experimental accounts have their own balances. All screenshots use simulated data.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="assets/desktop-portfolio-light.png">
  <img src="assets/desktop-portfolio.png" alt="The demo portfolio with weekly change, equity history, positions and activity" width="100%">
</picture>

## First run

Open the packaged application or use `make desktop-run`. To explore without a daemon, use `make desktop-demo`. The command-line demo uses a separate Preview directory. All desktop actions are paper-only. No exchange credentials are needed.

| Goal | Where to start |
| --- | --- |
| Watch an existing trial without restarting it | Run `ballast-desktop --monitor 9100` with its actual loopback health port. Only public health and telemetry are available. Missing ledger values appear as dashes. |
| Create an independent paper portfolio | Choose the venue and markets on the welcome screen and start a local portfolio. The app launches its sibling engine in the profile's Paper directory. |
| Reconnect to a desktop-enabled daemon | Use `ballast-desktop --attach /absolute/path/to/session` or select its session directory in Settings. The engine must have been started with `run --desktop-dir /absolute/path/to/session`. |
| Keep different experiments separate | Pass a separate absolute directory to `--profile` for each experiment. Keep it private to your operating system account. |

A fresh ledger starts **halted**. Inspect the venue, feed, market selection and Risk view first. To allow paper entries, stop the managed engine in Settings, wait for it to exit, select **Clear stopped switch**, enter an audit reason and confirm. Start the same profile again and check Risk. The running bridge refuses a clear. A separately managed engine keeps its own stop and clear procedure.

The kill switch blocks new entries. Risk-reducing exits can still run while the engine is on. A halt or shutdown can leave inventory open. Pausing new entries on a strategy slot is a separate operation. Check the exit owner on Strategies and Risk before changing a slot with inventory.

## Using the app

Press `⌘ K` on macOS or `Ctrl K` on Windows and Linux. Type a screen name or market symbol, move with the arrow keys and press Enter. Escape dismisses the search. On smaller screens the sidebar collapses to icons. Hover for labels and scroll to reach lower sections.

Select a position to open **Markets**. Use **Compare** for a second chart with its own indicators and a linked time cursor. **Replay** freezes the candle history and hides later quotes while you step through it. **Snapshot** saves the visible window as a PNG in your profile. Check for private data before sharing.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="assets/desktop-markets-light.png">
  <img src="assets/desktop-markets.png" alt="The Markets screen with closed candles, a moving average, volume and the history navigator" width="100%">
</picture>

| View | What it tells you |
| --- | --- |
| Portfolio | Primary account equity, weekly change in UTC, cash, exposure, drawdown in the loaded history, recent fills and audit events. Choose a time range to see the gain or loss between visible marks. Mark recent activity reviewed to count later events in the available window. |
| Markets | Candles, alternate chart styles, volume, EMA, SMA, Bollinger bands, Donchian channels, VWAP, RSI, MACD, ATR and ADX. Pan, zoom, draw, compare, replay, take a snapshot or set a price alert. Indicator warmup depends on available bars. |
| Strategies | Inspect the built-in library and preview a slot change. A separate setting controls paper comparisons. |
| Activity | Inspect signals, rejections, fills, order history and decisions. Expand a fill to write a private note. Search includes your notes. |
| Analytics | Browse daily changes on the UTC calendar. Review complete and partial weeks, costs and paired comparisons. Missing data and short histories limit what can be concluded. |
| Analyst | Ask about portfolio changes, the latest fill, recent rejections, weekly performance, strategy, news, the macro calendar or indicators. Follow the evidence link to the relevant view. |
| Research | Replay a compatible strategy on the selected market and interval. The simulator splits contiguous closed candles into time windows and repeats the analysis at a higher cost assumption. The latest 30 results stay in the profile. |
| Risk | Check feed freshness, the last evaluated candle for each interval, switch state, account flags, remaining inventory and exit ownership. |
| Settings | Select the source, appearance, clock, login behavior, notification hours, tray privacy and optional local model. |

Recent history is bounded. The desktop requests snapshots about every two seconds and chart updates about every thirty seconds. Monitoring older engines gives only the series included in their telemetry. Chart estimates may differ from the engine's longer running indicators. Research uses simulated fills on the loaded sample and has no path to promote a strategy or trade. It cannot establish future profitability.

## Background operation

Closing the window hides it when a tray is available. Use the macOS menu bar, Windows notification area or Linux desktop indicator to return, open Activity, ask the analyst, or review a halt. Privacy mode masks money in the tray and uses generic alerts. The main window and exported screenshots still show values.

**Quit Ballast Desktop** ends the UI and its alerts. The paper daemon remains separate. To stop the managed engine too, use Settings before quitting. Login startup and resuming an existing paper profile are separate opt-ins. Neither clears the switch. Sleep, shutdown and logout can interrupt monitoring.

Linux needs a desktop indicator host for the tray. If the tray is unavailable, closing the window quits the desktop. Check **Settings → Workspace** for the current behavior.

## Analyst boundaries

The built-in analyst uses recorded evidence and deterministic calculations. It can show a review dialog for exact requests such as “Switch slot A to Trend Breakout” or “Pause paper comparisons”. Only the desktop confirmation can submit the change. The model has no command channel. It cannot place orders, change risk rules, clear the switch or enable live mode.

For questions outside the built-in vocabulary, an optional loopback model suggests a relevant screen. A topic guess alone never produces an account figure or an action. Neap packs the classification contract. The desktop rejects unknown topics and extra fields, and falls back to built-in analysis on failure. The question goes to the selected local server, so leave private details out. This model is separate from the engine's news and macro experiments. Chat history persistence is off by default.

In Settings, discover an existing local OpenAI-compatible server by port or select a pinned Qwen2.5 GGUF download and supply the full path to a trusted installation of `llama-server`. The app checks the size and SHA-256 of the downloaded weights. The runtime and weights are optional and separate from the packages. Inference can run locally after setup. Fresh exchange prices, external news and initial downloads require connectivity.

## Storage and architecture

Open **Settings → Paper session** to find your profile. Preferences, chart layouts, optional history, study results and notes use `preferences.sqlite`. On first upgrade the app reads the previous window size and chart preferences from `layout.ron` when available. The old file stays in place. The managed engine has a separate `Paper/paper.sqlite`, config copies, local reports and its own session directory. Keep the entire profile off shared storage. Do not share session descriptors, logs, databases or unredacted screenshots.

The desktop worker communicates with the opt-in engine service over authenticated loopback TCP on an ephemeral port. The per-session descriptor contains the connection material. Unix restricts the descriptor to the owner. On Windows use a private user profile with restricted inherited permissions. The client verifies the session and the engine checks the revision before applying a command. If another client changes state, refresh and review again. This transport is local to one machine. Never expose it via a proxy.

The TUI and standard daemon invocation continue to work independently. The desktop uses the engine's library for strategy definitions, research and indicator math. The daemon owns the operational ledger and risk decisions. No launch service is installed by a normal build.

## Development and packaging

Install Git and [rustup](https://rustup.rs/). Use the cargo and rustc shims from rustup on your PATH. The engine, protocol, client and terminal use [Rust 1.89.0](../rust-toolchain.toml). Entering `desktop/` selects [Rust 1.99.1](../desktop/rust-toolchain.toml) for the [pinned Rune revision](../desktop/Cargo.toml). The first build downloads the compiler, dependencies and Rune source. The Make targets below run from the repository root.

- On macOS install the Xcode command line tools.
- On Ubuntu 24.04 install the D-Bus, X11, Wayland, Vulkan and packaging prerequisites from the [desktop workflow](../.github/workflows/desktop.yml). The AppImage uses the same system libraries as the Debian package.
- On Windows use the MSVC toolchain and C++ build tools. NSIS builds the installer. For the demo, run `cargo run --locked -- --demo` inside `desktop/`.

A graphical session and compatible graphics driver are required to open the native app.

| Command | Purpose |
| --- | --- |
| `make desktop-build` | Build the release application and copy the engine alongside it |
| `make desktop-verify` | Run format, lint and test checks for the protocol, client, desktop, engine and TUI |
| `make desktop-gallery` | Render the welcome screen and all nine demo screens into `desktop/target/gallery` |
| `make desktop-screenshots` | Refresh the light and dark Portfolio and Markets images in `docs/assets` at double resolution |
| `make desktop-package` | Build the macOS app ZIP or x86-64 Linux Debian package and AppImage |

For a single capture, run the following from `desktop/`. Capture mode requires `--demo` and ignores saved profiles, including notes, local paths and account data. Use `--width` and `--height` for the logical window size and `--scale 1` or `--scale 2` for pixel density.

```sh
cargo run --locked -- --demo --page markets --theme light --scale 2 --capture markets.png
```

To build the Windows installer, run the following from the repository root in PowerShell.

```powershell
cargo build --locked --release --manifest-path engine/Cargo.toml --bin ballast-engine
Push-Location desktop
cargo build --locked --release --bin ballast-desktop
Pop-Location
./ops/desktop/package.ps1
```

Outputs and checksums go to `desktop/target/dist`. These are development builds. macOS uses ad hoc signing. Windows installers are unsigned. Test distribution signing, upgrades and removal before publishing a release.

The automated suite includes a local mock feed and desktop session tests. An additional opt-in smoke test starts a temporary halted daemon with public market data. On macOS or Linux, run it from the repository root with networking available.

```sh
cargo build --locked --manifest-path engine/Cargo.toml --bin ballast-engine
(cd desktop && cargo build --locked)
cp engine/target/debug/ballast-engine desktop/target/debug/
(cd desktop && cargo test --locked managed_profile_daemon_lifecycle -- --ignored)
```

Before treating a build as unattended, run an isolated 72-hour paper trial on the target system. Exercise close and reopen, sleep and wake, networking loss, engine restart, notification privacy, a failed model request and a second attachment. Check memory, reconnect behavior, state after login and duplicate-process prevention. Confirm the ledger matches the displayed control totals. A short smoke test does not cover that trial.
