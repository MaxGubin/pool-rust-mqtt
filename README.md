# pool-rust-mqtt

My board layout: https://www.espboards.dev/esp32/esp32-c6-super-mini/

## Scripts

Building, flashing (USB and over Wi-Fi), tests and bus debugging are done with the scripts in
[`scripts/`](scripts/README.md). Wi-Fi and MQTT passwords go in `.scripts/secret_environment.sh`,
which is git-ignored; copy it from `scripts/secret_environment.template.sh`.
