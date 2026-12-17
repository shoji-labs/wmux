# Changelog

## [1.0.0](https://github.com/shoji-labs/wmux/compare/v0.20.0...v1.0.0) (2026-12-17)


### ⚠ BREAKING CHANGES

* installing wmux now puts a `tmux` command on PATH.

### Features

* select and copy a pane's text with the mouse, and paste with a right click ([#83](https://github.com/shoji-labs/wmux/issues/83)) ([068c6ec](https://github.com/shoji-labs/wmux/commit/068c6ec49c06748d610e2a74d7c80cec7fd15d88))
* the mouse wheel scrolls back through a pane's history ([#79](https://github.com/shoji-labs/wmux/issues/79)) ([2f4b4e8](https://github.com/shoji-labs/wmux/commit/2f4b4e8dea92913486b93d6773a6ae5f0f8a6a8e))
* tmux.exe is a small launcher, and winget installs it as the tmux command ([#86](https://github.com/shoji-labs/wmux/issues/86)) ([60cc87f](https://github.com/shoji-labs/wmux/commit/60cc87fcc6ce94e5a0f27ea571e953039aadbe26))
* wmux ships as tmux.exe too, so what calls tmux finds it ([#82](https://github.com/shoji-labs/wmux/issues/82)) ([d3ce4d1](https://github.com/shoji-labs/wmux/commit/d3ce4d18c12aa3bb0d9f948a8263f3d77247b394))

## [0.20.0](https://github.com/shoji-labs/wmux/compare/v0.19.0...v0.20.0) (2026-12-14)


### Features

* drag a pane border with the mouse, and resize panes from the keyboard, as tmux does ([#77](https://github.com/shoji-labs/wmux/issues/77)) ([749efd8](https://github.com/shoji-labs/wmux/commit/749efd8fc8c44c5260f1e035ec53b7320f9bc385))

## [0.19.0](https://github.com/shoji-labs/wmux/compare/v0.18.2...v0.19.0) (2026-12-14)


### Features

* wmux -V names the commit, machine and profile of an unpublished build ([#75](https://github.com/shoji-labs/wmux/issues/75)) ([16c434c](https://github.com/shoji-labs/wmux/commit/16c434c3cb4ea43f48132375f67cce87c7d3aeb2))

## [0.18.2](https://github.com/shoji-labs/wmux/compare/v0.18.1...v0.18.2) (2026-12-14)


### Bug Fixes

* a local build installed like a release still reports -dev ([#73](https://github.com/shoji-labs/wmux/issues/73)) ([a09deae](https://github.com/shoji-labs/wmux/commit/a09deaecaff674f379a031398851c90d85dac8a9))

## [0.18.1](https://github.com/shoji-labs/wmux/compare/v0.18.0...v0.18.1) (2026-12-14)


### Bug Fixes

* the status line clock and titles update without a key press ([#71](https://github.com/shoji-labs/wmux/issues/71)) ([b19d6bb](https://github.com/shoji-labs/wmux/commit/b19d6bbbef368d8b0d433c4258af1904b736c2dd))

## [0.18.0](https://github.com/shoji-labs/wmux/compare/v0.17.0...v0.18.0) (2026-12-14)


### Features

* development builds report a -dev version ([#69](https://github.com/shoji-labs/wmux/issues/69)) ([3f97ca6](https://github.com/shoji-labs/wmux/commit/3f97ca6982d28f3fea8907b00eb7f04580213aa7))

## [0.17.0](https://github.com/shoji-labs/wmux/compare/v0.16.1...v0.17.0) (2026-12-14)


### Features

* the status line shows the active pane's title and the time, as tmux does ([#67](https://github.com/shoji-labs/wmux/issues/67)) ([8e0b7d3](https://github.com/shoji-labs/wmux/commit/8e0b7d3734e5c211ceb5343fa4233b5df142c8d8))

## [0.16.1](https://github.com/shoji-labs/wmux/compare/v0.16.0...v0.16.1) (2026-12-14)


### Bug Fixes

* a pane shown after a split or window switch draws what its program wrote ([#65](https://github.com/shoji-labs/wmux/issues/65)) ([38284f9](https://github.com/shoji-labs/wmux/commit/38284f9eb6f70202a7f70c093f2ff89f334638db))

## [0.16.0](https://github.com/shoji-labs/wmux/compare/v0.15.0...v0.16.0) (2026-12-14)


### Features

* tmux-style status line, pane borders and prefix keys in every attached terminal ([#63](https://github.com/shoji-labs/wmux/issues/63)) ([3d380b7](https://github.com/shoji-labs/wmux/commit/3d380b778dc948277565e3b12dc63b44895bf7ba))

## [0.15.0](https://github.com/shoji-labs/wmux/compare/v0.14.0...v0.15.0) (2026-12-14)


### Features

* the server's UI as one ShojiTty application in wmux-panes.dll ([#61](https://github.com/shoji-labs/wmux/issues/61)) ([2531bac](https://github.com/shoji-labs/wmux/commit/2531bac7697c6a6953c24eacdbc898429c2d657a))

## [0.14.0](https://github.com/shoji-labs/wmux/compare/v0.13.4...v0.14.0) (2026-12-13)


### Features

* development builds use a server of their own ([#59](https://github.com/shoji-labs/wmux/issues/59)) ([cde476d](https://github.com/shoji-labs/wmux/commit/cde476d39a2ec70e2f3fdaf447a59f0de7457320))

## [0.13.4](https://github.com/shoji-labs/wmux/compare/v0.13.3...v0.13.4) (2026-12-13)


### Bug Fixes

* give the shell its screen back when detaching, as tmux does ([#54](https://github.com/shoji-labs/wmux/issues/54)) ([2a6e77d](https://github.com/shoji-labs/wmux/commit/2a6e77de2bac0289fb0ead92087c9571ac5ed5d2))

## [0.13.3](https://github.com/shoji-labs/wmux/compare/v0.13.2...v0.13.3) (2026-12-13)


### Bug Fixes

* **ci:** close superseded winget pull requests instead of failing the release ([#50](https://github.com/shoji-labs/wmux/issues/50)) ([77db3cb](https://github.com/shoji-labs/wmux/commit/77db3cbe24b0ceb5526ee81e12dbf2eb07093616))
* keep development builds from taking over the installed wmux's console windows ([#51](https://github.com/shoji-labs/wmux/issues/51)) ([b746b29](https://github.com/shoji-labs/wmux/commit/b746b29232687d0d3ab447f0ad1a9ff59103c565))

## [0.13.2](https://github.com/shoji-labs/wmux/compare/v0.13.1...v0.13.2) (2026-12-13)


### Bug Fixes

* let winget validate wmux by exiting cleanly when run without a command ([#48](https://github.com/shoji-labs/wmux/issues/48)) ([a60b80f](https://github.com/shoji-labs/wmux/commit/a60b80f9eb833e9a622923385d7a8768422e02ac))

## [0.13.1](https://github.com/shoji-labs/wmux/compare/v0.13.0...v0.13.1) (2026-12-13)


### Bug Fixes

* stop a session freezing for good when a resize cuts wide text ([#43](https://github.com/shoji-labs/wmux/issues/43)) ([9764f3a](https://github.com/shoji-labs/wmux/commit/9764f3a2b936b69483fdb79e1e4f9367b9db11b0))


### Performance Improvements

* stop pane redraws from stalling on garbage collection ([#45](https://github.com/shoji-labs/wmux/issues/45)) ([e0da203](https://github.com/shoji-labs/wmux/commit/e0da203f1758e4cd79ed82a6e265f331f50b5496))

## [0.13.0](https://github.com/shoji-labs/wmux/compare/v0.12.0...v0.13.0) (2026-12-13)


### Features

* split a window into panes, as tmux does ([#41](https://github.com/shoji-labs/wmux/issues/41)) ([177d1d1](https://github.com/shoji-labs/wmux/commit/177d1d14894cf9a21c9155e5cbb5811227f0502f))

## [0.12.0](https://github.com/shoji-labs/wmux/compare/v0.11.0...v0.12.0) (2026-12-13)


### Features

* give a session windows, as tmux does ([#39](https://github.com/shoji-labs/wmux/issues/39)) ([daac097](https://github.com/shoji-labs/wmux/commit/daac097219f1bfbdd6fe2303838f16e0e1d0c9d6))

## [0.11.0](https://github.com/shoji-labs/wmux/compare/v0.10.0...v0.11.0) (2026-12-12)


### Features

* hold --legacy sessions in the one server ([#37](https://github.com/shoji-labs/wmux/issues/37)) ([88d9e3a](https://github.com/shoji-labs/wmux/commit/88d9e3a9e391682c4b39b87a669371d20b7548d8))

## [0.10.0](https://github.com/shoji-labs/wmux/compare/v0.9.1...v0.10.0) (2026-12-12)


### Features

* host default-terminal programs in the one server ([#35](https://github.com/shoji-labs/wmux/issues/35)) ([8a588da](https://github.com/shoji-labs/wmux/commit/8a588da580aca93cbb9607dbbbcab253d7c1493e))

## [0.9.1](https://github.com/shoji-labs/wmux/compare/v0.9.0...v0.9.1) (2026-12-12)


### Bug Fixes

* stop losing a command sent the moment a session appears ([#33](https://github.com/shoji-labs/wmux/issues/33)) ([70e8b45](https://github.com/shoji-labs/wmux/commit/70e8b457dcd39e4e068b6597a7285b807230add6))

## [0.9.0](https://github.com/shoji-labs/wmux/compare/v0.8.0...v0.9.0) (2026-12-12)


### Features

* hold every session in one server, as tmux does ([#31](https://github.com/shoji-labs/wmux/issues/31)) ([2ece095](https://github.com/shoji-labs/wmux/commit/2ece09540255ff6773e4d929302c28c864192ca4))

## [0.8.0](https://github.com/shoji-labs/wmux/compare/v0.7.1...v0.8.0) (2026-12-12)


### Features

* answer tmux's questions about sessions, windows and panes ([#29](https://github.com/shoji-labs/wmux/issues/29)) ([2a6cb98](https://github.com/shoji-labs/wmux/commit/2a6cb985356ebad04fc4691b1d60faf5ac18cf21))

## [0.7.1](https://github.com/shoji-labs/wmux/compare/v0.7.0...v0.7.1) (2026-12-12)


### Bug Fixes

* name Shoji Labs as the copyright holder ([#27](https://github.com/shoji-labs/wmux/issues/27)) ([3c36505](https://github.com/shoji-labs/wmux/commit/3c36505c64a6ded6035142b24f9182de2d980ee7))

## [0.7.0](https://github.com/shoji-labs/wmux/compare/v0.6.1...v0.7.0) (2026-12-12)


### Features

* answer to tmux's command names ([#25](https://github.com/shoji-labs/wmux/issues/25)) ([e48e1a8](https://github.com/shoji-labs/wmux/commit/e48e1a804654a9dd31b71a40d959c2396c18ade2))

## [0.6.1](https://github.com/HomeOps/wmux/compare/v0.6.0...v0.6.1) (2026-11-23)


### Bug Fixes

* let wmux start on machines without the VC++ runtime ([#23](https://github.com/HomeOps/wmux/issues/23)) ([b1d9f26](https://github.com/HomeOps/wmux/commit/b1d9f2609ae9ba37a15b35270827759483ad75fa))

## [0.6.0](https://github.com/HomeOps/wmux/compare/v0.5.2...v0.6.0) (2026-11-23)


### Features

* let wmux host console programs as the default terminal ([#19](https://github.com/HomeOps/wmux/issues/19)) ([bb7501b](https://github.com/HomeOps/wmux/commit/bb7501be54410990975af3ccb405f6fe3e23344f))

## [0.5.2](https://github.com/HomeOps/wmux/compare/v0.5.1...v0.5.2) (2026-11-22)


### Bug Fixes

* find the built wmux binary in end-to-end tests ([#20](https://github.com/HomeOps/wmux/issues/20)) ([4c55f95](https://github.com/HomeOps/wmux/commit/4c55f952a4b71b6eca38f6a026e8fbe44ec35f0f))

## [0.5.1](https://github.com/HomeOps/wmux/compare/v0.5.0...v0.5.1) (2026-10-15)


### Bug Fixes

* keep legacy console windows off the user's desktop ([#15](https://github.com/HomeOps/wmux/issues/15)) ([9b78d72](https://github.com/HomeOps/wmux/commit/9b78d722fae106ed86e8849b2f2a2ab2c8fb5811))

## [0.5.0](https://github.com/HomeOps/wmux/compare/v0.4.0...v0.5.0) (2026-10-15)


### Features

* ship native ARM64 builds ([#13](https://github.com/HomeOps/wmux/issues/13)) ([2e4f5ca](https://github.com/HomeOps/wmux/commit/2e4f5ca7eade2b5dce72a6c1e51be45640a12c57))

## [0.4.0](https://github.com/HomeOps/wmux/compare/v0.3.2...v0.4.0) (2026-10-15)


### Features

* add legacy console sessions, named keys and colour capture ([#10](https://github.com/HomeOps/wmux/issues/10)) ([15bc1b6](https://github.com/HomeOps/wmux/commit/15bc1b64f9c01281879e8340acbd0354e0ae4a12))

## [0.3.2](https://github.com/HomeOps/wmux/compare/v0.3.1...v0.3.2) (2026-08-03)


### Bug Fixes

* embed version metadata and stop building a packer-shaped binary ([#7](https://github.com/HomeOps/wmux/issues/7)) ([96fa66e](https://github.com/HomeOps/wmux/commit/96fa66e699f0ecfc72b303e6d043673c44b43633))

## [0.3.1](https://github.com/HomeOps/wmux/compare/v0.3.0...v0.3.1) (2026-08-02)


### Bug Fixes

* restore win32-input-mode decoding and default run depth to 2 ([fd11f64](https://github.com/HomeOps/wmux/commit/fd11f6498e1bf09a40b755041c4350fd629f9396))

## [0.3.0](https://github.com/HomeOps/wmux/compare/v0.2.0...v0.3.0) (2026-08-02)


### Features

* add headless run, send, and capture for scripted sessions ([434a901](https://github.com/HomeOps/wmux/commit/434a9014269867860024e6a770d1cde1a6206e4d))
* add wmux detach to free a client without the prefix key ([3faf552](https://github.com/HomeOps/wmux/commit/3faf552acc32a20312498b6dbbec908babd25c91))
* let wmux detach default to the session it is running inside ([f5a98d8](https://github.com/HomeOps/wmux/commit/f5a98d888ab5281d60ddbd6ad8abfee85ab55210))


### Bug Fixes

* read console input via ReadFile so the detach prefix is intercepted ([06f4e7b](https://github.com/HomeOps/wmux/commit/06f4e7ba5e30002560c0ed6970b9a3df823f7555))

## [0.2.0](https://github.com/HomeOps/wmux/compare/v0.1.0...v0.2.0) (2026-08-02)


### Features

* terminal session persistence for Windows ([757a816](https://github.com/HomeOps/wmux/commit/757a816a36084fc8d2b3950bf77e5624d046dd76))
