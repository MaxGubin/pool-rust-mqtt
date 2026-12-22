# Template for .scripts/secret_environment.sh, the only file in .scripts/ (git-ignored).
#   mkdir -p .scripts && cp scripts/secret_environment.template.sh .scripts/secret_environment.sh
# then fill in the values. The scripts in scripts/ load it; the firmware build compiles these
# values in, so changing them needs a rebuild and a flash or OTA update.

# Wi-Fi the controller joins (WPA2 personal).
WIFI_SSID="my-network"
WIFI_PW="my-wifi-password"

# MQTT broker (Mosquitto from server/) and the controller's login there
# (the `pool-controller` user created by server/setup.sh).
MQTT_URL="mqtt://192.168.1.10:1883"
MQTT_USER="pool-controller"
MQTT_PW="my-mqtt-password"

# Optional: local time zone as a POSIX TZ string, for the controller clock sync.
# Default: US Pacific ("PST8PDT,M3.2.0,M11.1.0").
# POOL_TZ="EST5EDT,M3.2.0,M11.1.0"
