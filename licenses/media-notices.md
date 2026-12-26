# Media source notices

RUA media integration code is MIT licensed; see the repository's [LICENSE](../LICENSE).
Camera and recording dependencies retain their own licenses and notices.

The source dependency versions are recorded in `Cargo.lock`. Additional Rust
license source copies and their provenance are under [licenses/rust](rust/README.md).
Recording-schema license texts are under [licenses/recording-schema](recording-schema/).
See [third-party notices](../THIRD_PARTY_NOTICES.md) for model and dependency attribution.

Native libraries such as WebRTC and FFmpeg retain their own licensing terms.
Any distribution of compiled binaries needs the notices for the libraries it
actually includes or links.

Linux media builds bundle libjpeg-turbo through turbojpeg-sys. This software
is based in part on the work of the Independent JPEG Group. The Rust license
inventory includes the libjpeg-turbo license under turbojpeg-sys.
