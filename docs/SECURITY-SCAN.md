# Security scanning

Every TapFeed release is scanned by [VirusTotal](https://www.virustotal.com/) with about 70 antivirus engines. The result is recorded here by the [VirusTotal scan workflow](../.github/workflows/virustotal.yml), and the newest one drives the badge in the README.

Compare the SHA-256 below with your download (`certutil -hashfile TapFeed-2.3.0.exe SHA256`, with your file's name, in a Windows terminal) to confirm you have the exact file that was scanned.

TapFeed is not code-signed yet, and it bundles a small Python runtime for the camera helper. A few antivirus engines flag programs like that out of caution, so a low count is usually a false positive; the full report names each engine.

| Release | File | Detections | Report | SHA-256 |
|---|---|---|---|---|
| [`v2.3.6`](https://github.com/zaifears/TapFeed/releases/tag/v2.3.6) | `TapFeed-2.3.6.exe` | 1 / 68 | [report](https://www.virustotal.com/gui/file/ab0e641823828abef920b95c48302b7dfbbdee132df804a4bf5c7c1a9191f361) | `ab0e641823828abef920b95c48302b7dfbbdee132df804a4bf5c7c1a9191f361` |
| [`v2.3.5`](https://github.com/zaifears/TapFeed/releases/tag/v2.3.5) | `TapFeed-2.3.5.exe` | 1 / 68 | [report](https://www.virustotal.com/gui/file/efa4f77df1f047017f2a48cf6ea1407cf308468f6e5ebf227cc69b7bbead3c35) | `efa4f77df1f047017f2a48cf6ea1407cf308468f6e5ebf227cc69b7bbead3c35` |
| [`v2.3.1`](https://github.com/zaifears/TapFeed/releases/tag/v2.3.1) | `TapFeed-2.3.1.exe` | 1 / 68 | [report](https://www.virustotal.com/gui/file/0994c1344382c0412c1db6e7a13649376fdb8c423e90517340d6f33e94da483f) | `0994c1344382c0412c1db6e7a13649376fdb8c423e90517340d6f33e94da483f` |
| [`v2.3.0`](https://github.com/zaifears/TapFeed/releases/tag/v2.3.0) | `TapFeed-2.3.0.exe` | 0 / 65 | [report](https://www.virustotal.com/gui/file/a878e58c63b642c6ba1b80dac5b5b86ff78c51fe2a0b3074ea7f0b0ad201e25a) | `a878e58c63b642c6ba1b80dac5b5b86ff78c51fe2a0b3074ea7f0b0ad201e25a` |
| [`v2.2.0`](https://github.com/zaifears/TapFeed/releases/tag/v2.2.0) | `TapFeed.exe` | 1 / 70 | [report](https://www.virustotal.com/gui/file/eb4e4265482f385a57c3e3b1a5e5295154c2275e26baf12339c58b41602c36c5) | `eb4e4265482f385a57c3e3b1a5e5295154c2275e26baf12339c58b41602c36c5` |
| [`v2.1.0`](https://github.com/zaifears/TapFeed/releases/tag/v2.1.0) | `TapFeed.exe` | 1 / 67 | [report](https://www.virustotal.com/gui/file/1e1cd1fa08d75a847fe6be76135a75718e3f84f554816f46e43dc91a2b33dc0f) | `1e1cd1fa08d75a847fe6be76135a75718e3f84f554816f46e43dc91a2b33dc0f` |
| [`v2.0.0`](https://github.com/zaifears/TapFeed/releases/tag/v2.0.0) | `TapFeed.exe` | 1 / 70 | [report](https://www.virustotal.com/gui/file/c1836268c1bf60fad9b860998b7fea9fc112e3d3dbb9273ed7d04534ce574ef3) | `c1836268c1bf60fad9b860998b7fea9fc112e3d3dbb9273ed7d04534ce574ef3` |
