This copy is from the `trouble-host 0.8.0` crates.io release (`OD-193`).
On bare-metal targets (`cfg(target_os = "none")`), it routes BLE Security Manager
(`AesCmac`, `ah`, `d1`, `c1`, `s1`) single-block AES-128 encryption through the
platform's hardware AES-128 peripheral (`__od_trouble_aes128_encrypt_block` in
`od-nrf` and `od-esp32`) via `cipher` traits, eliminating the software `aes`
crate from embedded firmware flash while keeping `aes` on host/std targets.
