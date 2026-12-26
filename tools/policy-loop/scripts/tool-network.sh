#!/bin/sh
# The filesystem holder starts tool commands, not the Pi agent.
# Keep its protocol descriptors and PID across namespace setup.
export PATH="$PATH:/usr/sbin:/usr/bin:/sbin:/bin"
exec unshare --net -- /bin/sh -ec 'ip link set lo up; exec "$@"' sh "$0.real" "$@"
