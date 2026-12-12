#!/usr/bin/env bash
# The GStreamer webrtcbin peer runs on the image's system Python 3 with python3-gi and
# GStreamer 1.24.2 (scripts/test-env/Dockerfile). Nothing to compile: verify GI imports
# and webrtcbin factory offline, then write the launcher.
set -euo pipefail
OUT=$1
HERE=$(cd "$(dirname "$0")" && pwd)
python3 -c '
import gi
gi.require_version("Gst", "1.0")
gi.require_version("GstWebRTC", "1.0")
gi.require_version("GstSdp", "1.0")
gi.require_version("GstRtp", "1.0")
from gi.repository import Gst, GstWebRTC, GstSdp, GstRtp, GLib
Gst.init(None)
wb = Gst.ElementFactory.make("webrtcbin", None)
assert wb is not None, "webrtcbin element missing"
print("GStreamer", Gst.version_string(), "webrtcbin ok")
'
cat > "$OUT/gstreamer-peer" <<LAUNCH
#!/usr/bin/env bash
exec python3 -u "$HERE/peer.py" "\$@"
LAUNCH
chmod +x "$OUT/gstreamer-peer"
