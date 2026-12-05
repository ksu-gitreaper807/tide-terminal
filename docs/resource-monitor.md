# Foreground resource monitor

Press **Ctrl+Shift+M** or click the bar-chart button in Tide’s toolbar. The sidebar belongs to the active tab. Its left edge is resizable, and the PTY resizes with the terminal viewport. Expand a process to see its arguments, parent, group, state, thread count, age and accounting details. An idle shell shows “No foreground command is running.” Graphs show up to 120 samples for the current visible workload and scale to the observed values. A gap means a rate could not be measured.

Change these options in `~/.config/tide/config.toml` or in a named profile:

```toml
[resource_monitor]
visible = false
width = 320.0
sample_ms = 500
discovery_ms = 1000
pss = false
pss_ms = 5000

[keybindings]
resource_monitor = "Ctrl+Shift+M"
```

Visibility and width set the initial state of new tabs. The shortcut and sampling settings reload with the other Tide preferences. An empty shortcut disables it. Use either theme family supported by Tide. PSS is optional and updates more slowly because each read walks memory mappings.

## How readings are collected

Tide reads Linux procfs directly. The existing PTY session supervisor provides the original leader identity (PID and start tick). The leader’s `/proc/PID/stat` reports the foreground process group of its controlling PTY. Tide discovers members of that group and their verified descendants, including a nested controlling terminal created by a foreground wrapper such as sudo or script. Linux can expose CPU and memory while restricting I/O counters, socket ownership or PSS for elevated processes. When an interactive shell owns the foreground, its jobs in other groups stay out of the results. Discovery refreshes on group changes and at the configured cadence. Basic tracking does not depend on Tide’s shell plugins.

The window starts one sampler on first use. It reads procfs off the UI and terminal I/O threads and publishes a complete snapshot after verifying the foreground group and process identities. The scheduler issues requests for the active visible sidebar only. Inactive tabs retain their visibility and width. Sampling stops when the sidebar closes, and the next visible interval starts a fresh graph and baseline. The worker parks between requests and needs no privileges or external tools.

- **CPU:** 100% means one logical CPU's worth of work. The machine percentage divides that value by the host’s online logical CPU count. Rates use deltas of user and kernel ticks divided by monotonic elapsed time. Individual rows show cumulative CPU time for that process, including its threads. The first sample and newly observed processes have no rate yet.
- **Memory:** RSS is the estimated sum of resident memory across visible processes and can count shared pages more than once. Peak RSS is the largest aggregate observed in the current sampling window. Virtual memory is address space. Optional PSS apportions shared mappings and is unavailable if a selected process denies that read. The host memory percentage uses total physical RAM.
- **Disk I/O:** Storage and logical counters are shown separately. Cached reads may increase logical bytes without increasing storage read bytes. Totals sum observable counter changes since sampling started. They do not include work completed before the first sample. Cancelled writes are shown separately; the monitor reports kernel-accounted storage activity rather than device throughput or utilization.
- **Elevated storage:** Tide’s sudo integration tries to place each invocation in a dedicated systemd user scope. When Linux blocks per-process storage counters, the sidebar uses aggregate cgroup v2 block I/O for the scoped workload. Scope totals start at launch. Cached reads can leave physical reads at zero. Scope coverage is partial if part of the workload leaves the scope. Tide keeps running the command if the user manager or I/O controller is unavailable. Per-process disk I/O and syscall counts remain subject to procfs permissions.
- **Network:** TCP receive and acknowledged send rates use Linux socket diagnostics matched to open descriptors of observed processes. If Linux restricts descriptor access, Tide can match sockets created in the sudo command’s scope on kernels that expose socket cgroup IDs. This fallback uses the existing systemd user scope and requires no extra privileges. A socket counts once even if both methods identify it. The count describes visible endpoints, so a loopback connection can have both endpoints in the workload. Totals start at the first sample. They estimate TCP payload in Tide’s network namespace and can miss short-lived connections or inherited sockets. UDP, link overhead and retransmitted bytes are outside these counters.
- **Coverage:** An em dash means unavailable or warming up. I/O coverage can be partial when processes exit, counters reset, or procfs denies access. Linux can fold waited children’s I/O into a parent. Tide skips the parent delta when a previously sampled child disappears that interval. Brief or unobserved children and other inherited accounting can still cause overcounts or undercounts.
- **Process scope:** Sampling can miss processes that start and exit between discoveries. Descendants that detach without a controlling terminal are outside the monitor’s scope. Shell builtins and custom nested shells can be indistinguishable from an idle prompt using job control alone. The tree shows executable names and PIDs, with arguments only in an expanded row. Tide keeps these arguments in memory for display and does not write them to a log or history store.

The collector publishes a backend-independent snapshot. A future cgroup v2 collector could improve short-lived child accounting where proper delegation and workload isolation are available.

## Ordered sudo output

For ordinary `sudo` invocations through Tide’s Bash, Zsh or Fish integration, terminal-bound stdout and stderr share the original PTY. This keeps a confirmation prompt in write order with its summary. Standard explicit file and pipe redirections and existing sudo aliases or functions keep their shell behavior. Combined terminal output remains available to append, but stderr routed to the same PTY cannot be recovered as a separate stream for those invocations. Shell invocations that bypass the helper, such as `command sudo`, use the original descriptor setup.
