


## [0.3.0](https://github.com/jayi0908/Asumi-Agent/compare/v0.2.0...v0.3.0) (2026-12-15)

### ⚙️ Miscellaneous Tasks

- Update CHANGELOG.md for v0.2.0 ([3d80305](https://github.com/jayi0908/Asumi-Agent/commit/3d80305cf9da01b3ddfb6c6685c84c7a19f8ec34))

### ✨ Features

- Add unified model registry, 6-style TTS, auto-look companion, and chat/crawler UX fixes ([05081c1](https://github.com/jayi0908/Asumi-Agent/commit/05081c1f10b320b751b9c7bd28566d4169538748))
- *(sing)* Add Asumi-RVC song cover studio, M4A library compression, UI polish, and updated docs ([b069a3e](https://github.com/jayi0908/Asumi-Agent/commit/b069a3ec13681b36ee599b60e5ba7a33ae0edfe1))

### 🐛 Bug Fixes

- *(crawler)* Detect unified SSO/CAS auth, auto-renew expired sessions, and surface 401 auth errors ([e9e6605](https://github.com/jayi0908/Asumi-Agent/commit/e9e6605aa66e41c211a5ea7b93062c3222d25612))

### 🚀 Performance

- Eliminate idle subprocess churn, unlock macOS App Nap, and throttle battery backdrop ([83ca518](https://github.com/jayi0908/Asumi-Agent/commit/83ca518796aeeb2c908eea347a64c87904bd2dea))




## [0.2.0](https://github.com/jayi0908/Asumi-Agent/compare/v0.1.0...v0.2.0) (2026-12-03)

### ⚙️ Miscellaneous Tasks

- Update CHANGELOG.md for v0.1.0 ([c9f7c1d](https://github.com/jayi0908/Asumi-Agent/commit/c9f7c1d7fb48d501a6629ddbb70fd4e962eaa971))

### ✨ Features

- Provider presets, WebDAV backup, read-only file inspection & click-through fade ([4449cb2](https://github.com/jayi0908/Asumi-Agent/commit/4449cb29f6c248f24874b79b8866ca887ac00f15))
- Windows adaptation, low-RAM pet optimization, DSH/DSHU theme polish & multi-workbench menu ([c59e1d3](https://github.com/jayi0908/Asumi-Agent/commit/c59e1d3af76b6127ea8d4e882b95fc43308fb060))

### 🐛 Bug Fixes

- *(bundle)* Resolve runtime resources, macOS AppleEvents & native Dynamic Lyrics ([caf2f4c](https://github.com/jayi0908/Asumi-Agent/commit/caf2f4c0bddda608b9722920a2468e27d645986e))
- *(audio)* Make NFC/NFD track resolution test self-contained for CI ([9e039e6](https://github.com/jayi0908/Asumi-Agent/commit/9e039e6534b38108acb01e9c96b4ded6fc5d80ed))

### 🚀 Performance

- *(bundle)* Slim installer size by 54% and add Windows x64 + arm64 CI ([6f0e844](https://github.com/jayi0908/Asumi-Agent/commit/6f0e8448518ea6617968881511606493625dd54c))




## [0.1.0](https://github.com/jayi0908/Asumi-Agent/releases/tag/v0.1.0) (2026-12-02)

### ⚙️ Miscellaneous Tasks

- Migrate Cherry Studio source (baseline 9ea7e850) to Tauri 2 ([d406bb9](https://github.com/jayi0908/Asumi-Agent/commit/d406bb9c4a2b174b482d115f00758584261291a4))
- Stop tracking runtime backend port artifact ([6fd058b](https://github.com/jayi0908/Asumi-Agent/commit/6fd058b43c4c27e3e37221441663f162869e0106))
- Drop Cherry symlink and port artifacts re-added by the decouple commit ([d61c531](https://github.com/jayi0908/Asumi-Agent/commit/d61c531abd4a5fb54e59bdedf3f6fc6a07978d3e))
- Switch macOS workflows to macos-latest cross-compile and sync pnpm-lock.yaml ([b27adc0](https://github.com/jayi0908/Asumi-Agent/commit/b27adc0cde9433aa8fd953383ee25e4989a51699))

### ✨ Features

- Initialize Asumi Agent project with Tauri and React ([3d28624](https://github.com/jayi0908/Asumi-Agent/commit/3d28624ebd4c4d3926ff20ee0e870f7254b2631d))
- Add settings management with models, assistants, and agents configuration ([6eb94bc](https://github.com/jayi0908/Asumi-Agent/commit/6eb94bcfb5d1710c324573c6174ea2c34a247ecc))
- Implement Asumi Skill with character config and streaming responses ([bfd8f10](https://github.com/jayi0908/Asumi-Agent/commit/bfd8f10b9c18ffc76a00df1d91364e124104c81e))
- *(asumi-plugins)* Add asumi-persona bundle (錦 あすみ persona) ([bd72769](https://github.com/jayi0908/Asumi-Agent/commit/bd727699e6b9c4c97b0f3c2412fbfd59549ddbe8))
- *(asumi-plugins)* Add asumi-desktop bridge + host package linking ([871a378](https://github.com/jayi0908/Asumi-Agent/commit/871a378b903eff6a5f75f81b3284ae976f9cf6b1))
- *(tauri)* Consume the asumi-desktop bridge (speak/notify/pet-state) ([fe167b9](https://github.com/jayi0908/Asumi-Agent/commit/fe167b9e3a5229179924b1468f01b0317973fb0a))
- *(tauri)* Pet window + script-aware TTS ([205e9be](https://github.com/jayi0908/Asumi-Agent/commit/205e9beb75bd4c7942191e62517a5a157bc9d962))
- *(dsh)* Migrate the Cherry provider and model into DSH settings ([33d1207](https://github.com/jayi0908/Asumi-Agent/commit/33d1207efaa18484549d44cf4c5a49101c6f156c))
- *(asumi)* Screen understanding, presence modes, and DSH quick invoke ([bdb8361](https://github.com/jayi0908/Asumi-Agent/commit/bdb8361e5cd6bec575b0d0294f35fba98aba1537))
- *(packaging)* Ship a self-contained app with a bundled engine and Node ([0aef082](https://github.com/jayi0908/Asumi-Agent/commit/0aef08272954934cad4378cff63d89f79c8e2974))
- *(packaging)* Make the bundle self-consistent and document the unsigned install ([ab07b2b](https://github.com/jayi0908/Asumi-Agent/commit/ab07b2b79e1833f7f331932310127e8c127afcee))
- *(shell)* Appearance modules, a settings window, and a themed tray icon ([305d028](https://github.com/jayi0908/Asumi-Agent/commit/305d028cfd8c85ebc12177d9efd39b88d65dd3c7))
- *(asumi-plugins)* Fall back to a cloud route when the primary model is down ([17f56b4](https://github.com/jayi0908/Asumi-Agent/commit/17f56b42b1286a244bcc4c84e01d2ff311e11083))
- *(voice)* Speak through the cloned Japanese model, with the line as two fields ([2094ea8](https://github.com/jayi0908/Asumi-Agent/commit/2094ea83f1b3a1767122f31910d19d80e23e3961))
- *(asumi-regenerate)* Re-ask one answer, and keep the old one ([a2f5188](https://github.com/jayi0908/Asumi-Agent/commit/a2f5188195f6408c366077bf82121ca69aeea909))
- *(shell)* Speak galgame-style line beats, timed to the voice ([4702242](https://github.com/jayi0908/Asumi-Agent/commit/4702242a6a17b6b2f3bb1a7f60b555098d2d331e))
- *(shell)* Two pet forms — the SD sticker or the layered game sprite ([f5f34b9](https://github.com/jayi0908/Asumi-Agent/commit/f5f34b98542c4cb19c99481969da3fd76602b300))
- *(asumi-say)* Split replies into line beats, with per-line expressions ([7efad44](https://github.com/jayi0908/Asumi-Agent/commit/7efad4401439cc3ccda511724d84caef0aaa7f2e))
- *(asumi-say)* Let /asumi force speech, and keep long answers silent ([5115034](https://github.com/jayi0908/Asumi-Agent/commit/5115034627f9f7f18fbf1af3eb74259d1ea54172))
- *(asumi-image)* Add new asset images for various categories and actions ([46c17e3](https://github.com/jayi0908/Asumi-Agent/commit/46c17e3861623f19a930cade8b7212259eced544))
- Standalone MCP desktop companion, authentic Asumi persona, bilingual subtitles & DSHU support ([0839146](https://github.com/jayi0908/Asumi-Agent/commit/0839146151715e0a8fb3491724399b164ae13ab6))
- DSH/DSHU/Antigravity integration, Gemini multimodal music analysis, 975Hei font & DSHU-style settings UI ([b36980a](https://github.com/jayi0908/Asumi-Agent/commit/b36980af1f2c1c46f46217e7e7b996a1bc1ed5d4))
- Quick Chat redesign, Dynamic Lyrics sync, sprite differential controls & DSH/Antigravity theme backgrounds ([9d624db](https://github.com/jayi0908/Asumi-Agent/commit/9d624db8537d34f27b14a6a91b7724ab639fae55))
- Extensible notification crawler with embedded browser recorder, pet scaling & readable READMEs ([e7295a1](https://github.com/jayi0908/Asumi-Agent/commit/e7295a180ece4277729b3162ff1448b89ec53045))

### 🐛 Bug Fixes

- Add macOS declaration in EN and JP README ([59ffe46](https://github.com/jayi0908/Asumi-Agent/commit/59ffe4671a904aab4101b351227bcd6580f7d7a6))
- *(build-engine)* Rebuild the engine tree when the plugins change ([449b050](https://github.com/jayi0908/Asumi-Agent/commit/449b050dea42f54cbd21026333bb23f8bfcde784))
- *(engine)* Stop leftover engines before starting a new one ([b93e41d](https://github.com/jayi0908/Asumi-Agent/commit/b93e41de505897f89c562a7e7840177e87800bf4))

### 📚 Documentation

- Update icon in README ([ac457f4](https://github.com/jayi0908/Asumi-Agent/commit/ac457f4cd317a9c99bebfde822872b6b13b39778))
- Add build instructions from source for macOS in README files ([c35ae2e](https://github.com/jayi0908/Asumi-Agent/commit/c35ae2edf6477fea015fdffdbc22a451491ee4a6))
- Add cherry-studio to Asumi-Agent migration plan ([35c8395](https://github.com/jayi0908/Asumi-Agent/commit/35c8395e1147254232aef9203c5499a5cc8a753c))
- Update backend port configuration and enhance Vite setup with multi-window support and path aliases ([868644e](https://github.com/jayi0908/Asumi-Agent/commit/868644e16b54e29dfef1a339bc79b84238b44185))
- DSH spike verification report ([f33a0a2](https://github.com/jayi0908/Asumi-Agent/commit/f33a0a2056ba133ff093ac50a7b1fa16fc2b4ea1))
- Refresh the feature list, the plugin table, and the dev setup ([b746864](https://github.com/jayi0908/Asumi-Agent/commit/b7468644dc668cb595b542ef11e325a4f710259d))
- Update multilingual READMEs with MCP architecture, Quick Chat, lyrics and theme features ([cb0ae83](https://github.com/jayi0908/Asumi-Agent/commit/cb0ae83c57391c056df07286ba489ae117d6d5fd))

### 🚜 Refactor

- [**breaking**] Decouple Asumi Agent from the Cherry Studio Tauri port ([2bb0150](https://github.com/jayi0908/Asumi-Agent/commit/2bb01508855c59b06588a952ee18600153bc9a03))
- *(asumi-fallback)* Decide at the request, and let the user nominate the fallback ([bb233f6](https://github.com/jayi0908/Asumi-Agent/commit/bb233f697f4a858fb632a6625cd4fe5d2621408d))


