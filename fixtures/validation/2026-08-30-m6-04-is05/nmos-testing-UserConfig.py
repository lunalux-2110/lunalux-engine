from . import Config as CONFIG

# LunaLux M6-04 conformance run (IS-05-01, and IS-04-01 re-run).
#
# The node under test does not register with a registry: that is M6-06.
# With DNS-SD left on, every registry-interaction test sits through
# DNS_SD_ADVERT_TIMEOUT and then fails for that one reason. Off, the API
# tests run — which are what M6-02 and M6-04 built.
CONFIG.ENABLE_DNS_SD = False

# macOS's AirPlay Receiver ("ControlCenter") holds port 5000, the suite's
# default PORT_BASE, so its mock services cannot all start there.
CONFIG.PORT_BASE = 8600
CONFIG.WEBSOCKET_PORT_BASE = 8700
