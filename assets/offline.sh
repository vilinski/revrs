# Check the actual namespaces before the reviewer reads stdin.
export PATH=/usr/bin:/bin
test "$(id -u)" = 65534
grep -Eq '^CapEff:[[:space:]]+0+$' /proc/self/status
grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
grep -Eq '^Seccomp:[[:space:]]+2$' /proc/self/status
test "$(ls /sys/class/net)" = lo
test ! -e /var/run/docker.sock
awk '
    $5 == "/" && $6 ~ /^ro,/ { root = 1; next }
    $5 ~ /^\/proc(\/(bus|fs|irq|sys|sysrq-trigger|asound|interrupts|keys|kcore|latency_stats|timer_list|timer_stats|sched_debug|scsi|acpi))?$/ { next }
    $5 ~ /^\/sys(\/(fs\/cgroup|firmware|devices\/virtual\/powercap))?$/ { next }
    $5 ~ /^\/dev(\/(pts|mqueue))?$/ { next }
    $5 ~ /^\/etc\/(hosts|hostname|resolv.conf)$/ { next }
    { bad = 1 }
    END { exit (!root || bad) }
' /proc/self/mountinfo
if (echo probe > /tmp/revrs-write-test) 2>/dev/null; then exit 2; fi
# Keep the shell as PID 1 so the timeout can kill its child.
env -i PATH=/usr/bin:/bin HOME=/nonexistent timeout -s KILL 600 /reviewer
exit $?
