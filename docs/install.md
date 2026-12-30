# Install Damson

[Windows](#windows) · [macOS](#macos) · [Build on Windows](#build-on-windows)

## Windows

1. Open [Damson releases](https://github.com/lemonjellydev/damson/releases).
   Under **Assets**, download **Damson-Windows-x64.zip**.
2. In File Explorer, right-click the ZIP, select **Extract All** and
   choose a folder you want to keep.
3. Open the extracted folder and double-click **damson.exe**. Leave the
   other files beside it. Damson uses the helper programs for media previews
   and screen sharing.

The Windows download is unsigned. Windows may show **Unknown publisher**.
If you are unsure where the file came from, stop and check the download
against the checksum in the release notes.

To check the ZIP, open the folder where you saved it. Right-click a blank
area, choose **Open in Terminal** and run this command in PowerShell.

```powershell
Get-FileHash .\Damson-Windows-x64.zip
```

Compare the **Hash** with the Windows SHA-256 in the release notes.
If they differ, delete the ZIP and any files you extracted from it.

[Add your first friend](guide.md#connect-two-profiles)

## macOS

Damson builds on your Mac from source. You need macOS 14.4 or later and
an Internet connection to download the build tools and libraries.

**damson-darwin-arm64.zip** in the release is the Apple silicon app for
[AgentHub](../AGENTHUB.md). It is not notarized by Apple, so macOS may block
it if you download it in a browser. To use Damson on its own, build it with
the steps below.

### Set up your Mac once

1. Open **Terminal** from **Applications → Utilities**. Type
   `xcode-select --install` and press Return. Follow the installer.
   If the tools are already installed, continue.
2. Follow the [Rust installation instructions](https://rust-lang.org/tools/install/).
   When installation finishes, quit Terminal and reopen it.

### Build and open Damson

1. Open [Damson releases](https://github.com/lemonjellydev/damson/releases)
   and download **Source code (zip)** under **Assets**. Double-click
   the ZIP to extract it if your browser hasn't already done so.
2. In Finder, open the extracted folder, then open **desktop**.
3. In Terminal, type `sh` followed by a space. Drag **build.sh** from
   Finder into Terminal and press Return. Keep the entire source folder
   together while the script downloads libraries and builds the app.
4. When Terminal says **Built**, go back to the extracted folder in Finder.
   Open **target** and drag **Damson.app** to **Applications**.
5. Open **Damson** from Applications. After it opens, you can delete the
   extracted source folder and ZIP to recover disk space.

If Terminal says Damson already exists in **target**, move the previous
app out of that folder before building again.

[Add your first friend](guide.md#connect-two-profiles)

## Build on Windows

The [Windows download](#windows) runs without build tools. The steps
below use Microsoft's compiler on an x64 PC. The release uses a different
[toolchain](../CONTRIBUTING.md#cross-compile-windows-x64-on-macos).
The native Windows build is unverified.

Install these tools before you start.

- [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/)
  with **Desktop development with C++** and a Windows SDK
- [Rust](https://rust-lang.org/tools/install/) with the default x64 MSVC toolchain
- [Git for Windows](https://gitforwindows.org/) and [NASM](https://www.nasm.us/)
  with `nasm` available on your PATH

Download **Source code (zip)** from [Damson releases](https://github.com/lemonjellydev/damson/releases)
and extract it. Open the extracted folder containing **README.md**.
Right-click an empty area in the folder and choose **Open Git Bash here**.
Run the following command.

```sh
sh desktop/build.sh
```

When the build finishes, open **target → Damson** and run **damson.exe**.
Keep the entire **Damson** folder together.
