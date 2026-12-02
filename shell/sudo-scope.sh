# Register this launcher with the user manager, then replace it with sudo.
# The PID, process group, descriptors and final exit status remain those of
# the command. Scope registration is optional and the command runs once.
if [ -r /sys/fs/cgroup/cgroup.controllers ] && command -v busctl >/dev/null 2>&1; then
    tide_unit=tide-sudo-$$.scope
    if command busctl --user --quiet --timeout=250ms call \
        org.freedesktop.systemd1 /org/freedesktop/systemd1 \
        org.freedesktop.systemd1.Manager StartTransientUnit \
        'ssa(sv)a(sa(sv))' "$tide_unit" fail 2 PIDs au 1 "$$" IOAccounting b true 0 \
        </dev/null >/dev/null 2>&1; then
        # The method queues a job. Wait briefly for the actual migration
        # so that sudo's first children inherit the scope.
        for tide_attempt in 1 2 3 4 5 6 7 8; do
            IFS= read -r tide_group < /proc/self/cgroup || break
            [ "${tide_group##*/}" = "$tide_unit" ] && break
            sleep 0.01
        done
    fi
fi
exec "$@"
