# Windows

[Scalable CLI](https://github.com/ScalableCapital/scalable-cli) · [Configuration](configuration.md) · [Command reference](commands.md)

## Installation

Download the Windows x64 ZIP from the
[latest release](https://github.com/ScalableCapital/scalable-cli/releases) and
[verify it before extraction](verify-releases.md#verify-a-windows-zip).
Open the extracted directory, keeping its license and notice files alongside
`scalable-cli.exe`. No Rust, MinGW or WSL installation is required.
In PowerShell, run:

```powershell
Get-FileHash .\scalable-cli.exe -Algorithm SHA256
.\scalable-cli.exe --version
.\scalable-cli.exe --help
```

Compare the EXE hash with the included `SHA256SUMS` after extraction. Download
authentication uses the signed manifest above. Windows or organization policies
may require approval before execution.

Use `scalable-cli.exe` to avoid a name conflict with Windows' Service Controller.
You can add its directory to your user `PATH`.

## Login

Complete browser login when prompted:

```powershell
.\scalable-cli.exe login
.\scalable-cli.exe whoami
.\scalable-cli.exe broker overview
.\scalable-cli.exe logout
```

Sessions use Credential Manager. Signing uses the TPM by default. See
[Windows credential storage](configuration.md#windows-credential-storage) for
requirements and alternatives, and [configuration file locations](configuration.md#configuration-file)
for the config path.

If login fails before phone approval appears, synchronize your system date and
time and retry.
