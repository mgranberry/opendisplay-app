This copy is from the esp-bootloader-esp-idf 0.7.0 crates.io release.
It backports the combined slot selection and image state write from
[esp-hal #7126](https://github.com/esp-rs/esp-hal/pull/7126) while retaining
the 0.7.0 APIs. Remove the vendored dependency when the X4 can use a release
with the upstream fix.
