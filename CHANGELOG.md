# Changelog

## [0.1.1](https://github.com/castwright/castwright/compare/castwright-v0.1.0...castwright-v0.1.1) (2026-12-03)


### Bug Fixes

* **config:** report parse errors without echoing the config ([d12c39e](https://github.com/castwright/castwright/commit/d12c39ed22a1c9cedcbe55657ff38ffdc84679ef))
* **config:** report parse errors without echoing the config ([6d10c39](https://github.com/castwright/castwright/commit/6d10c393df4e388befa8299ef43eb9e3760e93bf))
* **import:** import cameras by their stable by-id path ([3ad8d8c](https://github.com/castwright/castwright/commit/3ad8d8cd71a28ec9cbf557150e300ddcc509e5d7))
* **import:** import cameras by their stable by-id path ([d755fd3](https://github.com/castwright/castwright/commit/d755fd3c627faf2c8f0cb1873e2d784baa63506a))
* **outputs:** encode at the canvas rate and catch dead RTMP servers sooner ([e09208f](https://github.com/castwright/castwright/commit/e09208f1510d65352a14e0929e8553127984ee26))
* **outputs:** encode at the canvas rate and catch dead RTMP servers sooner ([cce03cd](https://github.com/castwright/castwright/commit/cce03cdf3b0dc33858713340f595deb53becacb3))
* **sources:** go offline within 3 s by default ([0cf110b](https://github.com/castwright/castwright/commit/0cf110b08a4e18d4cd8fdea07944e04facb5e646))
* **sources:** go offline within 3 s by default ([06de426](https://github.com/castwright/castwright/commit/06de426f570434a3d8d7b1079e1c6d9386c6dbb7))


### Performance Improvements

* **browser:** repaint pages that aren't on program once a second ([4040353](https://github.com/castwright/castwright/commit/40403538b74697abb1421f1905337b10b39fda12))
* **browser:** repaint pages that aren't on program once a second ([8c726b3](https://github.com/castwright/castwright/commit/8c726b3f3481a063158d43706f4578e6afccc33c))
* **compositor:** shrink layers and masks before the GPU upload ([201dfde](https://github.com/castwright/castwright/commit/201dfde240d59f9518a67720bb169cf252dff481))
* **compositor:** shrink layers and masks before the GPU upload ([f706bcf](https://github.com/castwright/castwright/commit/f706bcf8f77d85a6c8dcbaa27fe91fcd3dfe0203))
* **outputs:** record the stream's encode instead of encoding twice ([2f2bd23](https://github.com/castwright/castwright/commit/2f2bd23d388baf8c38237d61b22de08837fbbdf1))
* **outputs:** record the stream's encode instead of encoding twice ([6c2bb1b](https://github.com/castwright/castwright/commit/6c2bb1bc5d8254e7c2cf1181bc5ab85314e6440e))

## 0.1.0 (2026-12-02)


### Features

* **api:** add an obs-websocket v5 subset for tools built for OBS ([99f4bc2](https://github.com/castwright/castwright/commit/99f4bc27c9d9263297ee462eadcdc5358620fb9f))
* **api:** add an obs-websocket v5 subset for tools built for OBS ([f435603](https://github.com/castwright/castwright/commit/f4356030b940461e0612d9a4064a65d053d8ab40))
* **api:** add the WebSocket API with events and token auth ([93f42b2](https://github.com/castwright/castwright/commit/93f42b24e347009f3572e5648125878a6edc48de))
* **api:** add the WebSocket API with events and token auth ([14ab910](https://github.com/castwright/castwright/commit/14ab9103297df87e708988d08e539b39b943f598))
* **browser:** add CEF helper process for browser sources ([8297ea7](https://github.com/castwright/castwright/commit/8297ea73880bfa0f92d3859130e562e2865bfd8b))
* **browser:** add CEF helper process for browser sources ([ff68fbb](https://github.com/castwright/castwright/commit/ff68fbbcff1039657716cb0ac56e19e14dd2d1fb))
* **core:** add config and scene model with validation ([4ae3e14](https://github.com/castwright/castwright/commit/4ae3e14822af8fd0a2b325c9e61c8219ab54f4d9))
* **core:** add config and scene model with validation ([b67a635](https://github.com/castwright/castwright/commit/b67a635bbad4c3f690aaa95419c8554e2b9d7ac9))
* **engine:** add pipeline supervisor with restart backoff and stats ([ea0aef7](https://github.com/castwright/castwright/commit/ea0aef7d1fe114b3d558cee7630852406e482346))
* **engine:** add pipeline supervisor with restart backoff and stats ([684d6b9](https://github.com/castwright/castwright/commit/684d6b965e7217eaf44e458795db661dc3aa3f9c))
* **engine:** add scene switching with cut and fade transitions ([c1815c3](https://github.com/castwright/castwright/commit/c1815c37b6d619afd1b51e69bfc819c83344d4ce))
* **engine:** add scene switching with cut and fade transitions ([c8a7de6](https://github.com/castwright/castwright/commit/c8a7de6fbb3a7720989f59c1a0042cfba3fabd32))
* **engine:** read stream keys from the system keyring ([573f2ef](https://github.com/castwright/castwright/commit/573f2ef8cafcc0b29a4db246465ae7ea3c4822cb))
* **engine:** read stream keys from the system keyring ([29b9a63](https://github.com/castwright/castwright/commit/29b9a63ef3f95703351d37ada080c34c8b6753f5))
* **import:** import OBS scene collections ([f379240](https://github.com/castwright/castwright/commit/f3792401b591c74dff5a2a3329ae49a60ec0ad17))
* **import:** import OBS scene collections with rotation, fit-to-box and UDP relay sources ([e9a3351](https://github.com/castwright/castwright/commit/e9a33513c3a8c5b2b6bdc55e34d74e6c0cb3f035))
* **media:** add audio mixer with volume, mute, sync offset and meters ([7234026](https://github.com/castwright/castwright/commit/72340265bcb33d05ce19489b71a51d42f57ed07b))
* **media:** add audio mixer with volume, mute, sync offset and meters ([db647b1](https://github.com/castwright/castwright/commit/db647b15cddc1569ae30d0a405f9091e340baf89))
* **media:** add crop, image masks and colour adjustment to the compositor ([0727c9a](https://github.com/castwright/castwright/commit/0727c9a4301b702253725259a9d70e5afe5d665a))
* **media:** add crop, image masks and colour adjustment to the compositor ([d50ce9a](https://github.com/castwright/castwright/commit/d50ce9ab88249a8a55993e8e0cf91c77dc2445b4))
* **media:** add GPU program compositor with per-source frame mailboxes ([56af5ca](https://github.com/castwright/castwright/commit/56af5ca364050ee6ff340166f072e0606d2b931c))
* **media:** add GPU program compositor with per-source frame mailboxes ([e08460f](https://github.com/castwright/castwright/commit/e08460fc7aeeef8431d62574ebbc1d71a6008e7d))
* **media:** add KDE window capture with persisted portal restore tokens ([7c68abc](https://github.com/castwright/castwright/commit/7c68abc66f739856e11f466fdb71137dee52bb3a))
* **media:** add KDE window capture with persisted portal restore tokens ([803e5d2](https://github.com/castwright/castwright/commit/803e5d2e9aa45049708990de3819691a196100b6))
* **media:** add media file, image and colour sources ([ba180d5](https://github.com/castwright/castwright/commit/ba180d54512b438e0af9c8f3a136415c7a11a5ff))
* **media:** add media file, image and colour sources ([a74e83f](https://github.com/castwright/castwright/commit/a74e83fe680f7b5c0eae9a13917d15d85af642bc))
* **media:** add PipeWire audio input that never falls back to another mic ([b22609a](https://github.com/castwright/castwright/commit/b22609a4d8d7ba7739dabaac5c6d71e207bf5d84))
* **media:** add PipeWire audio input that never falls back to another mic ([daf6f41](https://github.com/castwright/castwright/commit/daf6f41fe2d63c9981b8b5af31ef16caddf34383))
* **media:** add SRT camera source with stall detection ([7130291](https://github.com/castwright/castwright/commit/713029117c75c8ec1e1af7bc2945794efa5485a4))
* **media:** add SRT camera source with stall detection ([b9806af](https://github.com/castwright/castwright/commit/b9806af51d7088651e3207e54ca2af8e2419d919))
* **media:** add V4L2, loopback and MJPEG camera sources ([3e4e75c](https://github.com/castwright/castwright/commit/3e4e75cfaeadd0b185aab03242c5719e780dd708))
* **media:** add V4L2, loopback and MJPEG camera sources ([8747c50](https://github.com/castwright/castwright/commit/8747c50666419c4ce77dba068d9d560a8a16d68a))
* **media:** encode once and fan out to isolated RTMP destinations, with recording and go-live ([23ca68a](https://github.com/castwright/castwright/commit/23ca68a0c692fde18f91925ab3b7bc9a86639c13))
* **media:** encode once and fan out to isolated RTMP destinations, with recording and go-live ([eb2a9a3](https://github.com/castwright/castwright/commit/eb2a9a36572f12012e453e8b18f71e6ca74a9bf7))
* **ui:** add the engine-served web control page ([7d4271a](https://github.com/castwright/castwright/commit/7d4271a41715e58d376b7a51421ad9e6d523585e))
* **ui:** add the engine-served web control page ([3bf911c](https://github.com/castwright/castwright/commit/3bf911c2031c3c0f871964a2f4bf8b836545cb0e))


### Bug Fixes

* **media:** use as_chunks for sample peaks (clippy on current stable) ([f70504f](https://github.com/castwright/castwright/commit/f70504fde923c77da78e08229556dac08c0ef5cd))


### Performance Improvements

* **media:** send compositor layers only when the source has a new frame ([721aad3](https://github.com/castwright/castwright/commit/721aad3d660bd7da0a133a4f86e3b9c536c805f0))
