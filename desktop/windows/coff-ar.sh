#!/bin/sh
# cc-rs requests ar operations. Use LLD's library writer for COFF objects.
set -eu
op=$1
archive=$2
shift 2
case "$archive" in
    "$CARGO_TARGET_DIR"/*/*.a) ;;
    *) exit 1 ;;
esac
case "$op" in
    s|sD|-s) test -s "$archive"; exit ;;
    cq|cqD|cr|crs|-cq|-crs|crsD) ;;
    *) echo "Unsupported archive operation" >&2; exit 1 ;;
esac
[ "$#" -gt 0 ]
for object do
    case "$object" in
        "$CARGO_TARGET_DIR"/*/*.o|"$CARGO_TARGET_DIR"/*/*.obj) test -f "$object" ;;
        *) exit 1 ;;
    esac
done
if [ -f "$archive" ]; then
    set -- "$archive" "$@"
fi
exec "$LLD_COFF" -flavor link /lib /machine:x64 "/out:$archive" "$@"
