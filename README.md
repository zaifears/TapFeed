<div align="center">

<img src="assets/tapfeed-512.png" alt="TapFeed logo: a white Tapo-style pan and tilt camera on a blue circle" width="120" height="120" />

# TapFeed

**Free, local desktop app for TP-Link Tapo cameras on Windows, macOS, and Linux — live view, SD card recordings, downloads, pan & tilt, two-way audio, and camera controls without Tapo Care.**

Previously named **Tapo-Viewer** ([old address](https://github.com/zaifears/tapo-viewer) redirects here).

[![Latest Release](https://img.shields.io/github/v/release/zaifears/TapFeed?color=00A4E4&label=Latest%20Release&style=for-the-badge)](https://github.com/zaifears/TapFeed/releases/latest)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-0078D6?style=for-the-badge)](https://github.com/zaifears/TapFeed/releases/latest)
[![Languages](https://img.shields.io/badge/Languages-10-6366F1?style=for-the-badge)](#languages)
[![Built with Rust](https://img.shields.io/badge/Built%20with-Rust-B7410E?style=for-the-badge&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![UI](https://img.shields.io/badge/UI-Tauri%202-24C8DB?style=for-the-badge&logo=tauri&logoColor=white)](https://tauri.app/)
[![Powered by PyTapo](https://img.shields.io/badge/Powered%20By-PyTapo%20v3.4.45-00A4E4?style=for-the-badge&logo=github&logoColor=white)](https://github.com/JurajNyiri/pytapo)
[![License](https://img.shields.io/badge/License-MIT-green?style=for-the-badge)](LICENSE)
[![Privacy](https://img.shields.io/badge/Camera%20traffic-Local%20only-success?style=for-the-badge)](#privacy)
[![VirusTotal](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fzaifears%2FTapFeed%2Fmain%2F.github%2Fbadges%2Fvirustotal.json&style=for-the-badge&logo=virustotal&logoColor=white)](docs/SECURITY-SCAN.md)

[Download](https://github.com/zaifears/TapFeed/releases/latest) | [Screens](#screens) | [Features](#features) | [Supported Cameras](#supported-tapo-cameras) | [FAQ](#faq) | [Languages](#languages)

</div>

## What is TapFeed?

TapFeed (previously named Tapo-Viewer) is a free, open-source desktop viewer for **TP-Link Tapo security cameras** on **Windows 10/11**, **macOS (Apple Silicon)**, and **Linux (x86_64)**. It plays live video, browses and downloads recordings from your camera's microSD card by calendar day, controls pan & tilt (with saved presets), supports two-way audio, privacy mode, and quick camera toggles, and works with Tapo Hubs (such as the H200) — all directly over your local home network with no Tapo Care cloud subscription.

## Download

Get the latest build from [Releases](https://github.com/zaifears/TapFeed/releases/latest):

- **Windows 10 / 11 (64-bit):** **`TapFeed-<version>.exe`** — double-click to run, nothing to install.
- **macOS (Apple Silicon):** **`TapFeed-<version>-macos-arm64.dmg`** — drag TapFeed to Applications.
- **Linux (x86_64):** **`TapFeed-<version>-linux-x86_64.deb`** or **`TapFeed-<version>-linux-x86_64.tar.gz`**.

## Screens

**Sign in**

<img src="https://i.ibb.co.com/bMzFcWrq/login-tapfeed.png" alt="TapFeed sign-in screen: camera IP address with a Test button, Camera Account username and password, optional Tapo app password" width="100%" />

**Camera**

<img src="https://i.ibb.co.com/C59n3G6v/image.png" alt="TapFeed camera screen: Tapo live view, a month calendar marking days with SD card recordings, and the list of that day's recordings" width="100%" />

**Downloads**

<img src="https://i.ibb.co.com/8nr97KYb/download-tapfeed.png" alt="TapFeed downloads screen: saved Tapo recordings with progress, play and show in folder" width="100%" />

## Features

| | |
|---|---|
| **Live view** | HD or SD RTSP live video with sound, full screen, and one-click screenshots |
| **Two-way audio** | Speak through the camera's built-in speaker (shown only on supported models) |
| **Pan, tilt & presets** | Arrow buttons, keyboard arrows, jump to saved positions, and save or delete presets on motorized cameras |
| **Privacy mode** | Turn the camera lens mask on or off from the toolbar while still browsing saved recordings |
| **Quick camera controls** | Inline drawer for Status LED, Night Vision (`Auto` / `On` / `Off`), Flip 180°, camera speaker & microphone volume, and manual siren (shown only when supported) |
| **SD card calendar & health** | Days with recordings are marked; view detection boxes & event markers, plus SD card storage usage and health |
| **Downloads** | Saved as `.mkv` video with the camera's sound, with progress, instant clip switching, and cancel |
| **Tapo Hub support** | Connect to a Tapo Hub (e.g. H200) and switch between paired child cameras over one shared session |
| **Plain-language problems** | Every error explains what happened and how to fix it |
| **Secure credential storage** | Passwords stay in your OS credential store (Windows Credential Manager, macOS Keychain, Linux Secret Service) only if you ask |
| **10 built-in languages** | English, বাংলা, Deutsch, Español, Français, Italiano, 日本語, Polski, Português (Brasil), and Türkçe |

**Lighter than Tapo-Viewer 1.x**, measured on the same PC: a ~62 MB download instead of 264 MB, opens in about 3 seconds instead of 24 to 47, and no longer unpacks 610 MB into the temp folder on every start.

## Supported Tapo cameras

TapFeed works with TP-Link Tapo cameras that offer a local **Camera Account** and RTSP live video, as well as **Tapo Hubs**:

- **Indoor (Pan & Tilt / Fixed):** C100, C110, C120, C121, C200, C210, C211, C212, C220, C225, TC70
- **Outdoor:** C310, C320WS, C325WB, C500, C510W, C520WS
- **Tapo Hub + Battery / Doorbell cameras:** H200 Hub with paired child cameras such as C420, C425, and D230 *(battery cameras usually do not expose RTSP live video, so TapFeed lets you browse/download their Hub SD card recordings and use supported camera controls)*

Pan & tilt, preset management, two-way audio, privacy mode, manual siren, and quick toggles appear automatically only when the connected camera reports support. See [TP-Link's RTSP camera list](https://www.tp-link.com/us/support/faq/4465/) for model details.

## Before you connect

Tapo cameras use two logins. TapFeed may need both:

| | Camera Account | Tapo app password |
|---|---|---|
| **What** | A username and password created inside the camera's settings | The password you use in the Tapo mobile app |
| **Where** | Tapo app → Camera → Settings → Advanced Settings → Camera Account | Your TP-Link ID |
| **Used for** | RTSP live video | Listing and downloading SD card recordings and camera controls |

Find the camera's IP in the Tapo app under **Device Info**. Use **Test** beside the IP to check connectivity. If your Tapo app password differs from your Camera Account password, tick **My Tapo app password is different**.

## FAQ

**Is TapFeed free?**
Yes. TapFeed is free and open source under the MIT License.

**Is there an official TP-Link Tapo PC app?**
TP-Link does not offer a native desktop app for Windows, macOS, or Linux. TapFeed is a free, open-source community desktop client built specifically for Tapo cameras.

**Do I need Tapo Care or the internet?**
No. TapFeed talks directly to your camera or Tapo Hub over your home Wi-Fi/LAN and reads the microSD card locally.

**Can I download Tapo SD card recordings to my PC or Mac?**
Yes. Pick any marked day in the calendar and click Download. Recordings are saved as `.mkv` video with sound, playable in VLC, mpv, and most video players.

**Does TapFeed work with Tapo C200, C210, C120, C320WS, or H200 Hub?**
Yes. Wired models like C200, C210, C120, and C320WS support live view, SD card downloads, and camera controls. On an H200 Hub, you can switch between paired child cameras to browse/download recordings and adjust supported settings.

**Is my password safe?**
Passwords go only to your camera on your local network. If you tick Remember, they are stored in your OS keychain (Windows Credential Manager, macOS Keychain, or Linux Secret Service), never in a plain text file.

**What happened to Tapo-Viewer?**
It was renamed to TapFeed. On first start, TapFeed migrates your Tapo-Viewer settings, saved passwords, and language files automatically.

## Languages

TapFeed includes **10 languages** out of the box (selectable on the Sign-in screen and in Settings; your chosen language is preserved across updates):

- **English** (`en`) — Watch TP-Link Tapo cameras on Windows, macOS & Linux; view and download microSD recordings locally without Tapo Care.
- **Deutsch** (`de`) — TP-Link Tapo Kameras kostenlos auf dem PC, Mac oder Linux ansehen, SD-Karten-Aufnahmen herunterladen und steuern (ohne Tapo Care Abo).
- **Español** (`es`) — Ver cámaras TP-Link Tapo en PC, Mac o Linux gratis, descargar grabaciones de la tarjeta microSD y controlar la cámara sin suscripción Tapo Care.
- **Français** (`fr`) — Voir vos caméras TP-Link Tapo sur PC, Mac ou Linux gratuitement, télécharger les enregistrements de la carte microSD et piloter la caméra sans abonnement Tapo Care.
- **Português (Brasil)** (`pt-BR`) — Ver câmeras TP-Link Tapo no PC, Mac ou Linux de graça, baixar gravações do cartão microSD e controlar a câmera sem assinatura Tapo Care.
- **Italiano** (`it`) — Vedere le telecamere TP-Link Tapo su PC, Mac o Linux gratis, scaricare le registrazioni dalla scheda microSD e controllare la telecamera senza abbonamento Tapo Care.
- **Polski** (`pl`) — Podgląd kamer TP-Link Tapo na komputerze (Windows, macOS, Linux), pobieranie nagrań z karty microSD i sterowanie kamerą bez subskrypcji Tapo Care.
- **日本語** (`ja`) — Windows・macOS・Linux で TP-Link Tapo カメラのライブ視聴、microSD カード録画のダウンロード、パン・チルト操作が無料でできるローカル専用アプリ（Tapo Care 不要）。
- **Türkçe** (`tr`) — TP-Link Tapo kameraları bilgisayarda (Windows, macOS, Linux) ücretsiz izleyin, microSD kayıtlarını indirin ve kamerayı Tapo Care olmadan yerel ağdan kontrol edin.
- **বাংলা** (`bn`) — Windows, macOS ও Linux-এ TP-Link Tapo ক্যামেরা লাইভ দেখুন, microSD কার্ডের রেকর্ডিং ডাউনলোড করুন এবং Tapo Care ছাড়াই ক্যামেরা নিয়ন্ত্রণ করুন।

**Improvements and new languages are very welcome!** Several bundled translations were drafted with AI — if anything sounds unnatural, please open a pull request editing [`desktop/ui/locales/`](desktop/ui/locales/). To add a new language:

1. Copy [`desktop/ui/locales/en.json`](desktop/ui/locales/en.json) to your language code (for example `sv.json`).
2. Translate the text while keeping keys and `{placeholders}` intact.
3. Add it to [`desktop/ui/locales/index.json`](desktop/ui/locales/index.json) and open a pull request.

## Privacy

TapFeed talks to your camera over your own network. Passwords are never sent anywhere else. The only internet request is the optional update check to GitHub, which sends no camera details.

Every Windows release is scanned by VirusTotal before publishing. See the [scan results and checksums](docs/SECURITY-SCAN.md).

## Build from source

Needs Rust (MSVC on Windows), Python 3.10+ with `pip install -r requirements.txt`, and 64-bit `libmpv` (`vendor/libmpv/libmpv-2.dll` on Windows).

```powershell
git clone https://github.com/zaifears/TapFeed.git
cd TapFeed
build_desktop.bat
```

Output: `dist\TapFeed.exe`.

## Thanks

Camera connection by **[pytapo](https://github.com/JurajNyiri/pytapo)** from [Juraj Nyíri](https://github.com/JurajNyiri). Video by [mpv](https://mpv.io).

Thank you for using TapFeed. Loved the project? [Buy me a coffee please!](https://shahoriar.bd/thanks)

Found a bug? Open the [issues page](https://github.com/zaifears/TapFeed/issues) and select **New issue**.

Made by [Shahoriar Hossain](https://github.com/zaifears). [MIT License](LICENSE). TapFeed is not affiliated with TP-Link; Tapo is a trademark of TP-Link.

<p align="center"><img src="assets/free_palestine.png" alt="Free Palestine" width="400" /></p>
