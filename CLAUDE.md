# FortiBar

## Keep-alive and auto-reconnect (built 2026-11-06)

### Why

One client's VPN (password login) dropped every few minutes. We monitored it
on 2026-11-06:

- With no traffic, the gateway closed the tunnel after 5–6 minutes. openfortivpn
  logged "Cancelling threads…" first, then pppd "Modem hangup". So the gateway
  closed the connection; there was no sleep or network change on the Mac. This
  fits FortiGate's default SSL-VPN idle timeout of 300s.
- After reconnecting (about 2s with the saved password), pinging an internal
  host every 10s kept it up for 18+ min with no drop.

The client OK'd working around the idle timeout with a keep-alive.

### What was built

1. **Keep-alive.** `Vpn.keepalive_host` (`src/config.rs`, validated by
   `parse_keepalive_host`). While Connected, `Tunnel::keep_alive`
   (`src/tunnel.rs`) pings it every `KEEPALIVE_INTERVAL` (60s) until the
   tunnel exits. It only logs changes between replying and not.
2. **Auto-reconnect.** `Vpn.auto_reconnect`. In `src/main.rs`:
   - A drop from Connected goes to `Status::Reconnecting` and
     `schedule_reconnect`, which waits `RECONNECT_DELAYS` (2/5/15/30/60s) and
     gives up after `MAX_RECONNECTS` (10).
   - A failed automatic attempt (`App::reconnecting`) schedules the next one
     instead of showing an alert.
   - Any user action (`connect`, `disconnect`, cancelling a sign-in or
     password window) calls `stop_reconnecting`.
   - A wrong password, a cert prompt or a sudo failure is never retried.
   - Uptime of at least `STABLE_AFTER` (60s) resets the attempt count.
   - The log is kept across automatic reconnects, so it still shows the drop.
   - `status_json` reports `reconnecting` and `reconnect_attempt`.

Both are set in Edit VPN (`src/form.html`).

### Tested (macOS, 2026-11-06)

- Keep-alive on (60s): stayed up for 12+ min with only the pings in the tunnel
  (1 packet out and 1 in per minute), every one answered.
- Keep-alive off, auto-reconnect on: the gateway dropped it after 5.0 min idle.
  FortiBar reconnected with the saved password in about 4s.

Not tested yet: Windows (not built or run there), SSO VPNs reconnecting,
giving up after 10 attempts.

## Several VPNs at once

Each VPN has its own `Conn` in `main.rs` (phase, tunnel, reconnect state),
so any number can be connected together. The **Multiple VPNs at Once** menu
item (on by default; off is the file `one-vpn-at-a-time` in the data folder,
`several_wanted`) turns that off: `connect` then disconnects the others
first, and the status JSON reports it as `multiple_vpns`. Turning it off
leaves what's already connected. The helper writes DNS to
`State:/Network/Service/fortibar-<pid>/DNS` and clears keys whose helper
is gone. It only uses DNS servers routed through its own pppN.

Shared routes: each helper records `<gateway host:port> <pppN> <started>`
and then its pushed routes (`a.b.c.d/len`) in `/var/run/fortibar/<pid>`
(removed on exit, stale ones cleared on start). VPNs on one gateway are
often pushed the same routes, but the kernel keeps one route per
destination, and the gateway doesn't always let every account through: a
server two accounts on one gateway were both pushed answered through only
one of them (seen 2026-12-18). So the VPN connected last gets them: every
2s each helper's `route_watch` reads the ppp routes (`ppp_routes`, from
netstat) and the records, and takes each of its routes that it's the newest
same-gateway owner of (`ROUTE_OWNER_AWK`), moving it from the older tunnel
or adding it when nobody has it. When the newest closes, the next newest
takes them back. It checks the exact route (address and length), not
`route get`: a broad pushed range like 172.16/12 on another tunnel would
otherwise look like the route was still there.

A pushed route that fails with "File exists" and is held by anything else
(a VPN on another gateway, another VPN client, the LAN) is left alone and
reported as "Routes: … so this VPN can't reach it", which the app turns
into one notification per connect (`on_route_line`). openfortivpn on macOS
deletes every route it pushed on exit, even ones whose add failed, so it
can take such a route from the other VPN; that VPN's watcher re-adds it.
The watcher is stopped first when the helper stops (`on_stop`), or it
would re-add the routes its own openfortivpn is deleting.

The route to the gateway itself also fails with "File exists" for a second
VPN on that gateway, but goes via the LAN router, so the "gateway ppp" match
skips it. Watching it would loop the tunnel's own traffic into itself once
the first tunnel deleted it on exit.

Gateway name: a gateway's internal DNS can answer its own name with an
internal address, so while one tunnel is up a second VPN to that gateway
would connect through the first tunnel. Each helper adds
`<public ip> <gateway host> # fortibar-<pid>` to `/etc/hosts` while it's up
(`pin_gateway`, from openfortivpn's "add host …: gateway <LAN router>"
line) and removes it on exit; `clear_stale` and `uninstall.sh` remove
leftovers. Edits go through `with_hosts_lock` (`lockf` on
`/var/run/fortibar/hosts.lock`): unpinning rewrites the file with `sed -i`,
and without the lock a concurrent append was lost or a removal undone in
6–8 of 40 concurrent pin/unpin cycles in a stress test (none with it).

Other gateways: the same split DNS can cover another saved VPN's gateway on
a different host under the same domain (vpn2.example.com while
vpn1.example.com is up), which then resolves to nothing or an internal
address and that VPN's sign-in page never loads. The app passes the other
saved gateways' names as the helper's 4th argument; `pin_other_gateways`
looks up the ones under this tunnel's DNS domains just before `set_dns` adds
the resolver (so the answer is still public, or another tunnel's pin) and
pins them with the same tag.

Full tunnel: once the tunnel is up the helper looks up 0.0.0.0/1 and
128.0.0.0/1 (`route -n get -net … -netmask 128.0.0.0`); if both go through
its pppN it prints "Routes: full tunnel", otherwise "Routes: split tunnel".
Don't use openfortivpn's "Registering route" lines: they only appear in a
Linux-only pppd mode, so every VPN looked full tunnel (seen 2026-12-18). The
scoped `default … pppN` routes (flag I) every ppp tunnel gets aren't a sign
of full tunnel either. The app stores it as `Vpn::full_tunnel`
and notifies (`warn_full_tunnel`) when a full-tunnel VPN is combined with
another; it doesn't block. Full-tunnel VPNs, and VPNs with overlapping
internal ranges, still can't be combined.

The helper runs under macOS's bash 3.2: with `set -u`, `${arr[*]}` of an
empty array is "unbound" and kills the script (or the output reader), and
there are no associative arrays (hence awk for route ownership).

Windows: each tunnel gets its own wintun adapter (`--interface=FortiBar-<id
prefix>`); openconnect would otherwise name it after the gateway. Untested.

Tested with a stubbed helper (fake openfortivpn, stub route/netstat/scutil
over a shared routing table): the newest same-gateway VPN takes shared
routes, the older one takes them back when it closes (also under a broad
range on a third tunnel), other-gateway clash left and re-added, full-tunnel
detection. With real tunnels (2026-12-18, older code): four VPNs at once,
three on one gateway; disconnecting one moved its shared routes to another.

## Security review (2026-11-13)

Fixed:

- openfortivpn links OpenSSL statically. Homebrew's dylibs are user-writable,
  and the NOPASSWD sudo rule made loading them a passwordless root.
  `setup.sh` (`check_no_user_libs`, `check_bin_parents`) refuses to install
  otherwise.
- Saved Microsoft session cookies are encrypted (`src/seal.rs`, key in the
  Keychain/Credential Manager as `FortiBar`/`file-key`). On startup,
  `seal::migrate_dir` encrypts any unencrypted `.cookies` left by older builds.
- A pinned cert that changes gets a warning dialog (`confirm_risky`), not the
  normal trust prompt.
- The sign-in webview only navigates to https/about:. The SAML callback and the
  `SVPNCOOKIE` domain are matched exactly.
- The control API caps connections at 8 and limits each request to 5s in total.
- CI: actions pinned by SHA, `contents: write` only in the tag-only release
  job, and a `.sha256` file published with the zip.

Accepted, documented in the README: the sudo rule lets any program running as
the user start the helper against any gateway, and gateway-pushed DNS domains
are used as is.

## Notes

- This repo is public: keep client names, gateway addresses, usernames and
  internal hosts out of code, tests, docs and this file.
- The tunnel log lives only in memory (`self.log`). `fortibar.log` is written
  only when you click Show Log. The control API `logs` command (see
  `src/control.rs`, port/token in `<data>/mcp.json`) reads it live.
- A helper change only takes effect after re-running `./setup.sh`, because the
  helper is installed into `/usr/local/libexec/fortibar`.
- Releases: pushing a `v*` tag makes `.github/workflows/windows.yml` build
  `FortiBar-windows-x64.zip` and attach it to a GitHub Release. The macOS
  asset isn't built by CI: run `./setup.sh --package` on an Apple Silicon Mac
  at the tagged commit, then `gh release upload <tag>` the zip and its
  `.sha256` from `dist/package/`.
- `setup.sh` builds Rust without `MACOSX_DEPLOYMENT_TARGET`: proc macros built
  for 12.0 won't load in rustc on macOS 27 ("mis-aligned LINKEDIT string
  pool"). A warm `target/` hides this, so test on a clean one.
