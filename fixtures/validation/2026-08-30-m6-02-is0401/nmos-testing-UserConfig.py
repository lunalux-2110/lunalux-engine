from . import Config as CONFIG

# LunaLux M6-02 conformance run.
#
# The node under test does not advertise itself over mDNS and does not
# register with a registry: that is M6-03 and M6-06 respectively, and both
# are explicitly out of M6-02's scope. With DNS-SD left on, every
# registry-interaction test would sit through DNS_SD_ADVERT_TIMEOUT and then
# fail for that one reason. Turning it off runs the Node API tests, which
# are what M6-02 built.
CONFIG.ENABLE_DNS_SD = False

# macOS's AirPlay Receiver ("ControlCenter") holds port 5000, the suite's
# default PORT_BASE, so its mock services cannot all start there.
CONFIG.PORT_BASE = 8600
CONFIG.WEBSOCKET_PORT_BASE = 8700
