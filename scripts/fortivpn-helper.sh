#!/bin/bash
# Root helper for FortiBar. Runs openfortivpn with a SAML session cookie or a
# username and password read from stdin, and wires the VPN's DNS servers into
# macOS (scutil), which openfortivpn itself cannot do (it only knows
# /etc/resolv.conf).
#
# usage: sudo fortivpn-helper <host:port> [trusted-cert-sha256] [dns-domains] [other-gateways]
#   trusted-cert-sha256: may be empty when a later argument is given
#   dns-domains: comma-separated, e.g. corp.example.com,example.net; names
#                under them go to the VPN's DNS servers, along with any
#                domains the gateway pushes
#   other-gateways: comma-separated gateway names of the other saved VPNs;
#                ones under this tunnel's DNS domains keep their public
#                address while it's up, so those VPNs can still sign in
#   stdin: SVPNCOOKIE=<value>
#      or: USER=<username>
#          <password>
#          then held open while the tunnel should stay up: EOF (the app
#          disconnecting, quitting or crashing) takes the tunnel down.
#
# Several helpers can run at once, one per VPN. Each keeps its own split-DNS
# key (fortibar-<pid>) and records its gateway, ppp interface, when it came
# up and its pushed routes in /var/run/fortibar/<pid>, so it can tell whose
# route it ran into, and the tunnel connected last can take shared routes.
#
# Lines starting "Routes: " are read by the app: "full tunnel" / "split
# tunnel" once the tunnel is up, and "… so this VPN can't reach it" for a
# pushed route that another VPN or network already has.
#
# setup.sh installs this root-owned next to the openfortivpn binary in
# /usr/local/libexec/fortibar and adds a sudoers rule for exactly this path.

set -u
PATH=/usr/bin:/bin:/usr/sbin:/sbin

DIR="$(cd "$(dirname "$0")" && pwd)"
OFV="$DIR/openfortivpn"
# One resolver per helper, so several tunnels can each wire in their own DNS.
DNS_PREFIX="State:/Network/Service/fortibar"
DNS_KEY="$DNS_PREFIX-$$/DNS"
# Root-owned, like /var/run itself, so only helpers can write records there.
STATE_DIR=/var/run/fortibar

GW="${1:-}"
CERT="${2:-}"
EXTRA_DOMAINS="${3:-}"
OTHER_GATEWAYS="${4:-}"

# Starts with a letter or digit, so openfortivpn can't read it as an option.
if ! [[ "$GW" =~ ^[A-Za-z0-9][A-Za-z0-9.-]*:[0-9]{1,5}$ ]]; then
	echo "ERROR: invalid gateway '$GW'" >&2
	exit 2
fi
if [[ -n "$CERT" ]] && ! [[ "$CERT" =~ ^[0-9A-Fa-f]{64}$ ]]; then
	echo "ERROR: invalid trusted cert digest" >&2
	exit 2
fi
# Length checked separately: macOS regex caps repeat counts at 255
# (RE_DUP_MAX), and a bigger {m,n} fails to compile, rejecting everything.
if ! [[ "$EXTRA_DOMAINS" =~ ^[A-Za-z0-9.,-]*$ && ${#EXTRA_DOMAINS} -le 1024 ]]; then
	echo "ERROR: invalid DNS domains" >&2
	exit 2
fi
if ! [[ "$OTHER_GATEWAYS" =~ ^[A-Za-z0-9.,-]*$ && ${#OTHER_GATEWAYS} -le 4096 ]]; then
	echo "ERROR: invalid other gateways" >&2
	exit 2
fi

IFS= read -r FIRST
if [[ "$FIRST" == USER=* ]]; then
	VPN_USER="${FIRST#USER=}"
	IFS= read -r SECRET || true
	if ! [[ "$VPN_USER" =~ ^[[:print:]]{1,64}$ ]]; then
		echo "ERROR: invalid username on stdin" >&2
		exit 2
	fi
	if [[ -z "$SECRET" || ${#SECRET} -gt 256 ]]; then
		echo "ERROR: invalid password on stdin" >&2
		exit 2
	fi
	# openfortivpn reads the password from stdin when none is configured.
	ARGS=("$GW" "--username=$VPN_USER")
else
	SECRET="$FIRST"
	if ! [[ "$SECRET" =~ ^(SVPNCOOKIE=)?[A-Za-z0-9%+/=._-]+$ ]]; then
		echo "ERROR: invalid cookie on stdin" >&2
		exit 2
	fi
	ARGS=("$GW" --cookie-on-stdin)
fi

WORK="$(mktemp -d /tmp/fortibar.XXXXXX)"
FIFO="$WORK/out"
mkfifo "$FIFO"

# Wires the VPN's DNS servers in as a split-DNS resolver: only names under the
# VPN's domains go to them. The resolver isn't tied to an interface, so its
# queries follow the routing table into the tunnel and leave from the tunnel
# address, which is the only source the gateway's DNS servers answer.
#
# There is deliberately no "all lookups via the VPN" mode. Overriding the
# primary service's DNS ties the servers to Wi-Fi/Ethernet, so queries leave
# from that interface's address, time out, and fall through to any public
# server in the list, which answers NXDOMAIN for internal names.
#
# Runs once the tunnel is up, so the gateway's routes are in place.
set_dns() {
	# "Got addresses: [10.1.2.3], ns [10.0.0.1, 10.0.0.2], ns_suffix [a.local;b.local]"
	# $2: this tunnel's interface (e.g. ppp1).
	local line="$1" iface="$2" ns suffix all="" servers="" domains="" s d via
	ns="$(sed -n 's/.*ns \[\([^]]*\)\].*/\1/p' <<<"$line")"
	suffix="$(sed -n 's/.*ns_suffix \[\([^]]*\)\].*/\1/p' <<<"$line")"
	for s in ${ns//,/ }; do
		[[ "$s" != "0.0.0.0" && "$s" =~ ^[0-9.]+$ ]] || continue
		all="$all $s"
		# Keep only servers reached through this tunnel. A public server the
		# gateway also lists (e.g. 8.8.8.8) can't know internal names, and
		# its NXDOMAIN could win over the real answer. With several VPNs up,
		# one routed into another VPN's tunnel isn't ours either.
		via="$(route -n get "$s" 2>/dev/null | awk '/interface:/ {print $2}')"
		if [[ -n "$iface" && "$via" == "$iface" ]] || [[ -z "$iface" && "$via" == ppp* ]]; then
			servers="$servers $s"
		fi
	done
	[[ -z "$servers" ]] && servers="$all"
	[[ -z "$servers" ]] && return
	for d in ${suffix//;/ } ${EXTRA_DOMAINS//,/ }; do
		d="${d#.}"
		# At least two labels: a bare "com" would send every .com lookup to
		# the VPN's DNS servers.
		[[ "$d" =~ ^[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)+$ && " $domains " != *" $d "* ]] && domains="$domains $d"
	done

	if [[ -z "$domains" ]]; then
		echo "DNS: the gateway sent DNS servers$servers but no DNS domains, so they aren't used." \
			"To resolve internal names, add the VPN's domains under DNS Domains in Edit VPN."
		return
	fi
	pin_other_gateways "$domains"
	scutil <<-EOF
		d.init
		d.add ServerAddresses *$servers
		d.add SearchDomains *$domains
		d.add SupplementalMatchDomains *$domains
		set $DNS_KEY
	EOF
	echo "DNS: names under$domains go to$servers"
	dscacheutil -flushcache 2>/dev/null
	killall -HUP mDNSResponder 2>/dev/null
}

# Records of the live FortiBar helpers ($STATE_DIR/<pid>), ours included.
live_records() {
	local f pid
	for f in "$STATE_DIR"/*; do
		pid="${f##*/}"
		[[ -f "$f" && "$pid" =~ ^[0-9]+$ ]] || continue
		[[ "$pid" == "$$" ]] || ps -p "$pid" -o command= 2>/dev/null | grep -q fortivpn-helper || continue
		echo "$f"
	done
}

# The gateway (host:port) of the running FortiBar tunnel on interface $1, or
# nothing if none has it (another VPN client, or a helper that's gone).
tunnel_gateway() {
	local f gw ifc
	for f in $(live_records); do
		[[ "$f" == "$STATE_DIR/$$" ]] && continue
		read -r gw ifc _ <"$f" || continue
		[[ "$ifc" == "$1" ]] && { echo "$gw"; return; }
	done
}

# Every route through a ppp interface, as "a.b.c.d/len pppN". netstat
# shortens them ("10.142/16", "172.16/12", "10" for 10/8). Scoped (I) and
# cloned (W) entries are left out: they aren't the pushed routes.
ppp_routes() {
	netstat -rn -f inet | awk '{
		ifc = ""
		for (i = 2; i <= NF; i++) if ($i ~ /^ppp[0-9]+$/) { ifc = $i; break }
		if (ifc == "" || $1 !~ /^[0-9]/ || $3 ~ /[IW]/) next
		split($1, a, "/"); n = split(a[1], o, ".")
		len = a[2]
		if (len == "") len = (n < 4 ? 8 * n : 32)
		for (i = n + 1; i <= 4; i++) o[i] = 0
		print o[1] "." o[2] "." o[3] "." o[4] "/" len, ifc
	}'
}

# Which of our routes this tunnel should take: reads the routing table
# (ppp_routes) and then the live records. A record is "gateway pppN started"
# and then the routes its gateway pushed. Among the tunnels to our gateway
# that were pushed a route, the one connected last (then the higher pid)
# gets it. Prints "add <route>" when nobody has it, or "move <route> <pppN>"
# when another tunnel to our gateway does. Anything else holding it is left.
ROUTE_OWNER_AWK='
function pid(f) { sub(/.*\//, "", f); return f + 0 }
FILENAME == table { held[$1] = $2; next }
FNR == 1 {
	ok = ($1 == gw)
	if (ok) { tun[$2] = 1; key = sprintf("%012d %010d", $3, pid(FILENAME)) }
	next
}
ok {
	if (FILENAME == me) mine[$1] = 1
	if (!($1 in best) || key > best[$1]) { best[$1] = key; owner[$1] = FILENAME }
}
END {
	# (Test "in" first: reading held[r] would create it.)
	for (r in mine) {
		if (owner[r] != me) continue
		if (!(r in held)) print "add", r
		else if (held[r] != iface && held[r] in tun) print "move", r, held[r]
	}
}'

# The routes our gateway pushed. Two VPNs on one gateway are often pushed
# the same ones, but the kernel keeps one route per destination, so only one
# tunnel can carry each, and the gateway may let only some accounts through.
# The VPN connected last gets it, since connecting a VPN is how the user asks
# for its servers. When that tunnel closes, the next most recent one that
# was pushed the route takes it back.
#
# A clash with anything else (a VPN on another gateway, another VPN client,
# the local network) is left alone and reported, since moving it would send
# one network's traffic into another.
#
# Arguments: our interface, the destinations openfortivpn couldn't add
# (" a b … ", "File exists"), then every pushed destination. Records ours in
# $STATE_DIR/$$ for the other helpers, then runs until the tunnel exits.
route_watch() {
	local iface="$1" clashed="$2" d r ifc cur gw act
	shift 2
	ppp_routes >"$WORK/table"
	: >"$WORK/mine"
	for d in "$@"; do
		# This destination's route: ours if we have it, else whose it is.
		r="" ifc=""
		read -r r ifc < <(awk -v d="$d" -v me="$iface" '
			index($1, d "/") == 1 { if ($2 == me) { print; found = 1; exit } if (first == "") first = $0 }
			END { if (!found && first != "") print first }' "$WORK/table") || true
		if [[ -n "$r" && "$ifc" == "$iface" ]]; then
			echo "$r" >>"$WORK/mine"
		elif [[ "$clashed" == *" $d "* ]]; then
			cur="$ifc"
			[[ -z "$cur" ]] && cur="$(route -n get "$d" 2>/dev/null | awk '/interface:/ {print $2}')"
			gw=""
			[[ "$cur" == ppp* ]] && gw="$(tunnel_gateway "$cur")"
			if [[ -n "$r" && -n "$gw" && "$gw" == "$GW" ]]; then
				echo "$r" >>"$WORK/mine"
			elif [[ -n "$gw" ]]; then
				echo "Routes: $d already goes through another VPN (gateway $gw), so this VPN can't reach it"
			else
				echo "Routes: $d already goes through ${cur:-another route}, so this VPN can't reach it"
			fi
		fi
	done
	sort -u -o "$WORK/mine" "$WORK/mine"
	{ head -n 1 "$STATE_DIR/$$"; cat "$WORK/mine"; } >"$STATE_DIR/$$.new" &&
		mv -f "$STATE_DIR/$$.new" "$STATE_DIR/$$"
	[[ -s "$WORK/mine" ]] || return 0
	while kill -0 "$OFV_PID" 2>/dev/null; do
		ppp_routes >"$WORK/table"
		# shellcheck disable=SC2046 # record paths are $STATE_DIR/<digits>
		while read -r act r ifc; do
			[[ "$act" == move ]] && route -n delete -net "$r" >/dev/null 2>&1
			route -n add -net "$r" -interface "$iface" >/dev/null 2>&1 || continue
			if [[ "$act" == move ]]; then
				echo "Routes: $r moved here from $ifc (this VPN connected later)"
			else
				echo "Routes: $r now goes through $iface"
			fi
		done < <(awk -v table="$WORK/table" -v gw="$GW" -v me="$STATE_DIR/$$" -v iface="$iface" \
			"$ROUTE_OWNER_AWK" "$WORK/table" $(live_records))
		sleep 2
	done
}

clear_dns() {
	printf 'remove %s\n' "$DNS_KEY" | scutil
	dscacheutil -flushcache 2>/dev/null
	killall -HUP mDNSResponder 2>/dev/null
}

# Once this tunnel's split DNS is in, the gateway's own name can fall under
# one of its domains (vpn.example.com under example.com), and the internal
# server answers with an internal address. A second VPN to that gateway then
# can't reach it: its sign-in page stays blank and openfortivpn can't connect.
# So pin the gateway's name to the public address we connected to, in
# /etc/hosts, for as long as this tunnel is up. Each helper tags its own line.
HOSTS=/etc/hosts
# Edits to $HOSTS go one helper at a time: unpinning rewrites the file (sed
# -i), so a pin appended by another helper meanwhile would be lost, and the
# next VPN to that gateway would resolve it to its internal address. lockf
# holds a kernel (flock) lock while it runs the command, which goes away
# with the process, so a helper that dies can't leave it stuck. If it isn't
# free after 10s (75: EX_TEMPFAIL), edit anyway rather than skip the pin.
with_hosts_lock() {
	local rc=0
	lockf -k -s -t 10 "$STATE_DIR/hosts.lock" "$@" || rc=$?
	if (( rc == 75 )); then
		rc=0
		"$@" || rc=$?
	fi
	return "$rc"
}
# $1: name, $2: its address.
pin_name() {
	local host="$1" ip="$2"
	[[ "$host" =~ ^[A-Za-z0-9][A-Za-z0-9.-]*$ && ! "$host" =~ ^[0-9.]+$ ]] || return
	[[ "$ip" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || return
	# shellcheck disable=SC2016 # expanded by that sh
	with_hosts_lock /bin/sh -c 'printf "%s\n" "$1" >>"$2"' sh "$ip $host # fortibar-$$" "$HOSTS"
	echo "DNS: $host stays at $ip while this tunnel is up"
}
pin_gateway() {
	pin_name "${GW%:*}" "$1"
}
# The same goes for the other VPNs' gateways: once this tunnel sends names
# under its DNS domains to the VPN's servers, a gateway under one of them
# (vpn2.example.com next to vpn1.example.com) would resolve to an internal
# address, or not at all, and that VPN couldn't sign in. So before the split
# DNS goes in, look each one up while the answer is still the public one
# (or another tunnel's pin) and keep it. $1: this tunnel's DNS domains.
pin_other_gateways() {
	local h d ip own domains
	own="$(tr '[:upper:]' '[:lower:]' <<<"${GW%:*}")"
	domains="$(tr '[:upper:]' '[:lower:]' <<<"$1")"
	for h in $(tr '[:upper:],' '[:lower:] ' <<<"$OTHER_GATEWAYS"); do
		[[ "$h" != "$own" ]] || continue
		for d in $domains; do
			[[ "$h" == "$d" || "$h" == *".$d" ]] || continue
			grep -q " $h # fortibar-$$\$" "$HOSTS" 2>/dev/null && break
			ip="$(dscacheutil -q host -a name "$h" 2>/dev/null | awk '/^ip_address:/ {print $2; exit}')"
			if [[ -n "$ip" ]]; then
				pin_name "$h" "$ip"
			else
				echo "DNS: couldn't look up $h, so it may not resolve while this tunnel is up"
			fi
			break
		done
	done
}
# $1: the helper pid whose lines go.
unpin_gateway() {
	[[ "$1" =~ ^[0-9]+$ ]] || return
	grep -q " # fortibar-$1\$" "$HOSTS" 2>/dev/null || return
	with_hosts_lock sed -i '' "/ # fortibar-$1\$/d" "$HOSTS"
}

# Everything comes from the command line; an empty --config stops openfortivpn
# looking for a config file under the sysconfdir it was built with.
ARGS+=(--config= --set-dns=0 --pppd-use-peerdns=0)
[[ -n "$CERT" ]] && ARGS+=(--trusted-cert "$CERT")

# Set up before openfortivpn starts, so a stop request can't slip past.
# sudo relays SIGTERM from the menu bar app to us; pass it on so openfortivpn
# tears down routes and pppd cleanly, and kill it if it hasn't after 10s.
OFV_PID=""
STOPPING=0
STOP_AT=0
WATCH_PID=""
on_stop() {
	[[ -z "$OFV_PID" ]] && exit 143
	(( STOPPING )) || { STOPPING=1; STOP_AT=$SECONDS; }
	# Stop the route watcher first, or it puts back the routes openfortivpn
	# deletes on its way out.
	[[ -f "$WORK/routes.pid" ]] && kill "$(<"$WORK/routes.pid")" 2>/dev/null
	kill -TERM "$OFV_PID" 2>/dev/null
}
# Runs however the helper ends, so a split-DNS resolver never outlives the
# tunnel it points into.
cleanup() {
	[[ -n "$WATCH_PID" ]] && kill "$WATCH_PID" 2>/dev/null
	# The route watcher, started from the output reader below.
	[[ -f "$WORK/routes.pid" ]] && kill "$(<"$WORK/routes.pid")" 2>/dev/null
	unpin_gateway "$$"
	clear_dns >/dev/null 2>&1
	rm -f "$STATE_DIR/$$" "$STATE_DIR/$$.new"
	rm -rf "$WORK"
}
trap on_stop TERM INT HUP
trap cleanup EXIT

# Resolvers and tunnel records left behind by helpers that were killed
# outright: the resolver older builds used, and any whose helper is no
# longer running.
clear_stale() {
	local key pid f
	printf 'remove %s/DNS\n' "$DNS_PREFIX" | scutil
	while read -r key; do
		pid="${key#"$DNS_PREFIX"-}"
		pid="${pid%/DNS}"
		[[ "$pid" =~ ^[0-9]+$ ]] || continue
		ps -p "$pid" -o command= 2>/dev/null | grep -q fortivpn-helper && continue
		printf 'remove %s\n' "$key" | scutil
	done < <(printf 'list %s-[0-9]*/DNS\n' "$DNS_PREFIX" | scutil | awk '{print $NF}')
	for f in "$STATE_DIR"/*; do
		pid="${f##*/}"
		[[ -f "$f" && "$pid" =~ ^[0-9]+$ ]] || continue
		ps -p "$pid" -o command= 2>/dev/null | grep -q fortivpn-helper || rm -f "$f"
	done
	while read -r pid; do
		ps -p "$pid" -o command= 2>/dev/null | grep -q fortivpn-helper || unpin_gateway "$pid"
	done < <(sed -n 's/.* # fortibar-\([0-9][0-9]*\)$/\1/p' "$HOSTS" | sort -u)
}
mkdir -p -m 755 "$STATE_DIR"
clear_stale >/dev/null 2>&1

# The app holds our stdin open while it wants the tunnel up. EOF means it
# disconnected, quit or crashed: stop, rather than leave a tunnel running
# that nothing shows or controls. (Background jobs get /dev/null as stdin,
# hence fd 3.)
exec 3<&0
(
	cat <&3 >/dev/null
	kill -TERM $$ 2>/dev/null
) &
WATCH_PID=$!

printf '%s\n' "$SECRET" | "$OFV" "${ARGS[@]}" >"$FIFO" 2>&1 3<&- &
OFV_PID=$!

(
	# Keep handling DNS even if the app went away and stdout is closed.
	trap '' PIPE
	# Strings, not arrays: macOS bash 3.2 calls an empty array unbound
	# under set -u, which would end this reader.
	addresses="" iface="" d="" half="" full=0 gw_ip="" started=""
	pushed=" " clashed=" "
	while IFS= read -r line; do
		echo "$line" 2>/dev/null
		case "$line" in
			*"Got addresses:"*) addresses="$line" ;;
			*"Interface ppp"*" is UP."*)
				iface="$(sed -n 's/.*Interface \(ppp[0-9]*\) is UP.*/\1/p' <<<"$line")" ;;
			# /sbin/route, run by openfortivpn for a pushed route through our
			# interface: "add net 10.1.2.0: gateway ppp1", with ": File exists"
			# when a route to it was already there. (Its route to the gateway
			# itself goes via the LAN router, so the "gateway ppp" part leaves
			# that one out.)
			"add net "*": gateway ppp"* | "add host "*": gateway ppp"*)
				d="${line#add * }"
				d="${d%%:*}"
				if [[ "$d" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ && "$pushed" != *" $d "* ]]; then
					pushed="$pushed$d "
					[[ "$line" == *": File exists" ]] && clashed="$clashed$d "
				fi ;;
			# The route to the gateway itself, through the LAN router:
			# "add host 203.0.113.5: gateway 192.168.1.1".
			"add host "*": gateway "*)
				d="${line#add host }"
				d="${d%%:*}"
				[[ -z "$gw_ip" ]] && gw_ip="$d" ;;
			*"Tunnel is up and running."*)
				if [[ -n "$iface" ]]; then
					started="$(date +%s)"
					printf '%s %s %s\n' "$GW" "$iface" "$started" >"$STATE_DIR/$$"
					# Full tunnel: both halves of the internet go through us,
					# whether openfortivpn replaced the default route or the
					# gateway pushed 0/1 + 128/1. (Its "Registering route" lines
					# only appear in a Linux-only pppd mode, so they can't tell.)
					full=1
					for half in 0.0.0.0 128.0.0.0; do
						[[ "$(route -n get -net "$half" -netmask 128.0.0.0 2>/dev/null |
							awk '/interface:/ {print $2}')" == "$iface" ]] || full=0
					done
					if (( full )); then
						echo "Routes: full tunnel: all traffic goes through $iface"
					else
						echo "Routes: split tunnel"
					fi
				fi
				[[ -n "$gw_ip" ]] && pin_gateway "$gw_ip"
				[[ -n "$addresses" ]] && set_dns "$addresses" "$iface"
				if [[ -n "$iface" && "$pushed" != " " ]]; then
					# shellcheck disable=SC2086 # dotted quads, checked above
					route_watch "$iface" "$clashed" $pushed &
					echo $! >"$WORK/routes.pid"
				fi ;;
		esac
	done <"$FIFO"
) &
READER_PID=$!

# Polls rather than blocking in `wait`, so a hung openfortivpn can be killed.
while kill -0 "$OFV_PID" 2>/dev/null; do
	if (( STOPPING && SECONDS - STOP_AT >= 10 )); then
		kill -KILL "$OFV_PID" 2>/dev/null
	fi
	sleep 1
done
wait "$OFV_PID"
rc=$?
wait "$READER_PID" 2>/dev/null
exit "$rc"
