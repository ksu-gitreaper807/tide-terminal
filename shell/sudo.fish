# Only merge the inherited Tide stderr PTY. A file, pipe or other explicit
# redirection must keep the descriptor the caller intended.
if test "$TIDE_SPLIT_CAPTURE" = 1; and test -n "$TIDE_PRIMARY_TTY"; and test -n "$TIDE_SUDO_SCOPE"; and not functions -q sudo
    function sudo
        # Fish applies its function's inherited redirections when spawning
        # an external command. Inspect fd 2 in that command's view.
        if command test /dev/fd/2 -ef "$TIDE_STDERR_TTY"; and test -c "$TIDE_PRIMARY_TTY"
            command /bin/sh -c "$TIDE_SUDO_SCOPE" tide-sudo sudo $argv 2>"$TIDE_PRIMARY_TTY"
        else
            command /bin/sh -c "$TIDE_SUDO_SCOPE" tide-sudo sudo $argv
        end
    end
end
