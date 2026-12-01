# sudo compares the output devices with its controlling terminal. Keep its
# inherited terminal output ordered while honoring caller-supplied redirections.
if [[ ${TIDE_SPLIT_CAPTURE-} == 1 && -n ${TIDE_PRIMARY_TTY-} ]] &&
    ! alias sudo >/dev/null 2>&1 && ! typeset -f sudo >/dev/null 2>&1; then
    function sudo {
        if [[ /dev/fd/2 -ef $TIDE_STDERR_TTY && -c $TIDE_PRIMARY_TTY ]]; then
            command sudo "$@" 2>"$TIDE_PRIMARY_TTY"
        else
            command sudo "$@"
        fi
    }
fi
