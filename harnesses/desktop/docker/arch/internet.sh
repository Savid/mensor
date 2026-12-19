#!/bin/bash
# Only the gateway owns NET_ADMIN. It has a fresh Docker bridge namespace.
set -euo pipefail
test -f /.dockerenv
iptables -P OUTPUT DROP
iptables -P INPUT DROP
iptables -A INPUT -i lo -j ACCEPT
iptables -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
iptables -A OUTPUT -o lo -j ACCEPT
for net in 0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 \
    172.16.0.0/12 192.0.0.0/24 192.168.0.0/16 198.18.0.0/15 224.0.0.0/4 240.0.0.0/4; do
    iptables -A OUTPUT -d "$net" -j REJECT
done
for resolver in 1.1.1.1 8.8.8.8; do
    for proto in udp tcp; do
        iptables -A OUTPUT -p "$proto" -d "$resolver" --dport 53 -j ACCEPT
    done
done
iptables -A OUTPUT -p tcp -m multiport --dports 80,443 -j ACCEPT
iptables -A OUTPUT -p udp --dport 443 -j ACCEPT
echo ready
exec setpriv --reuid=lab --regid=lab --clear-groups --bounding-set=-all --no-new-privs sleep infinity
