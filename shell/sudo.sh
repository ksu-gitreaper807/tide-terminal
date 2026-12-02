# sudo compares the output devices with its controlling terminal. Keep its
# inherited terminal output ordered while honoring caller-supplied redirections.
if [[ ${TIDE_SPLIT_CAPTURE-} == 1 && -n ${TIDE_PRIMARY_TTY-} && -n ${TIDE_SUDO_SCOPE-} ]] &&
    ! alias sudo >/dev/null 2>&1 && ! typeset -f sudo >/dev/null 2>&1; then
    function sudo {
        if [[ /dev/fd/2 -ef $TIDE_STDERR_TTY && -c $TIDE_PRIMARY_TTY ]]; then
            command /bin/sh -c "$TIDE_SUDO_SCOPE" tide-sudo sudo "$@" 2>"$TIDE_PRIMARY_TTY"
        else
            command /bin/sh -c "$TIDE_SUDO_SCOPE" tide-sudo sudo "$@"
        fi
    }
fi
