# ShareCraft

Website: [share.thinecraft.io](https://share.thinecraft.io)

To build and run the current development build, and for what it does and does not do, see [BUILDING.html](BUILDING.html). It needs a PostgreSQL database. In development the settings come from `.env` (copied from `.env.example`); an installation can use a settings file instead, written by `sharecraft-server setup` and named with `--settings`. The four file editors, where each fork comes from, and what has been checked are described in [editors.html](editors.html).

ShareCraft is the planned open-source SharePoint alternative in the ThineCraft family. Its purpose is to provide a shared workspace for organizations to create intranet sites, team portals, knowledge bases, and other collaborative content experiences.

## Install

### Windows

The installer is new and has not yet been tried on a real server. It needs 64-bit Windows and administrator rights. To try ShareCraft without installing services, there is also a zip package ([packaging/windows/README.html](packaging/windows/README.html)).

#### Download and check

1. Download `ShareCraft-Setup-<version>.exe` and `ShareCraft-Setup-<version>.exe.sha256` from the [Releases page](https://github.com/ThineCraft/ShareCraft/releases). (No release has been published yet; until then you can [build the installer](BUILDING.html#installer).)
2. Check that the file is the one published. In PowerShell, run `Get-FileHash .\ShareCraft-Setup-<version>.exe` and compare the `Hash` with the value in the `.sha256` file (capital or small letters make no difference).
3. Run the installer. It is not code-signed, so Windows SmartScreen may warn you: choose **More info**, then **Run anyway**, after checking the hash.

#### What it asks

- **Bring over** the ShareCraft you already run from the zip package (see below), or **Set up later**.
- **Database:** ShareCraft's own PostgreSQL (simplest), or a PostgreSQL you already have (version 15 or later; an empty database, or ShareCraft's own, with an account that can create tables; you can require TLS).
- **Address:** who can reach ShareCraft, and how:
  - *Only on this computer* (`http://127.0.0.1:8787`).
  - *A public address, HTTPS from a proxy or tunnel in front:* you give the `https://` address and the proxy's IP addresses or ranges.
  - *A public address, HTTPS by ShareCraft itself,* with Let's Encrypt or your own certificate and key files.
- **Live editing** in GridCraft, WordCraft or PdfCraft (optional, off unless ticked).
- **Administrator:** the email address and password of the first account.

**Let's Encrypt:** the public name must point at this server, and ports 443 and 80 must be reachable from the internet (Let's Encrypt checks on 443; 80 sends plain `http://` visitors to HTTPS). The email address is optional. The installer adds Windows Firewall rules for ShareCraft's own ports only. A firewall outside Windows, such as an Azure network security group, is yours to open.

**Your own certificate:** the installer copies the certificate and key into `C:\ProgramData\ShareCraft\tls`, which only SYSTEM, Administrators and the ShareCraft service can read. To renew, run the installer again with `/CERT="C:\path\new-certificate.pem" /KEY="C:\path\new-key.pem"`.

**Malware scanning:** the installer adds a stand-in scanner that finds only the harmless EICAR test file. It protects nothing. Point ShareCraft at your own ICAP scanner in the administrator's **Malware scanner** setting.

#### Where things are kept

| Folder | What is in it |
| --- | --- |
| `C:\Program Files\ShareCraft` | The program, the editors and PostgreSQL's programs |
| `C:\ProgramData\ShareCraft` | Settings (`sharecraft.env`), database (`db`), files (`data`), logs (`logs`), certificate copies (`tls`) |

It runs as the Windows services **ShareCraft**, **ShareCraft PostgreSQL** (with ShareCraft's own database only) and **ShareCraft Scanner (stand-in)**, which start with Windows. Both folders are fixed.

**File-share libraries** must have a stored share login, because the service runs as its own account and not as you.

#### Changing settings later

From an elevated PowerShell, run `setup` with the option to change, for example:

```powershell
& "C:\Program Files\ShareCraft\sharecraft-server.exe" --settings "C:\ProgramData\ShareCraft\sharecraft.env" setup --public-address https://share.example.com
```

`--public-address` on its own changes the address and leaves HTTPS as it was. On an install that was only on this computer, that means HTTPS from a proxy or tunnel in front. For HTTPS by ShareCraft itself with Let's Encrypt, add `--https acme`.

Then run the installer again, which restarts the services and sets the firewall rules to match.

To switch to your own certificate, do these two steps in this order:

1. Run `setup` with `--https files --tls-cert "C:\path\certificate.pem" --tls-key "C:\path\key.pem"`.
2. Run the installer with `/CERT="C:\path\certificate.pem" /KEY="C:\path\key.pem"`. It copies the files into `C:\ProgramData\ShareCraft\tls`, where the service can read them. The installer refuses these files until step 1 has been done.

#### Upgrading

Run the newer installer. It asks no questions about the database or address, stops the services, replaces the program and starts them again. The new version updates the database when it starts. If the upgrade fails early, the old version is started again; if it fails later, the message says to run the installer again. An older installer refuses to install over a newer ShareCraft. Back up `C:\ProgramData\ShareCraft` (with the services stopped), or your own database and the `data` folder, before upgrading.

#### Removing

Use **Apps & features**. It removes what the installer put there, the services and the firewall rules. It keeps `C:\ProgramData\ShareCraft` (database, files and settings) unless you answer **Yes** to "Also delete the database and all ShareCraft files?". Installing again uses the kept data. A silent removal (`"C:\Program Files\ShareCraft\uninstall.exe" /S`) never deletes it.

#### Silent install

Run from an elevated PowerShell. Put any value that contains `/` or a space in quotes; an unquoted value with a `/` is refused before anything changes.

```powershell
$p = Start-Process .\ShareCraft-Setup-<version>.exe -Wait -PassThru -ArgumentList '/S', '/ADDRESS=https', '/PUBLIC="https://share.example.com"'
$p.ExitCode   # 0 done, 2 failed or refused, 3 a newer ShareCraft is installed
```

| Option | Values (default first) |
| --- | --- |
| `/S` | Silent |
| `/DATABASE=` | `own`, `existing` |
| `/ADDRESS=` | `local`, `proxy`, `https` |
| `/PUBLIC=` | The `https://` address, needed with `proxy` and `https` |
| `/PROXIES=` | Proxy addresses or ranges, joined by commas (`127.0.0.1,::1`), for example `/PROXIES="10.0.0.0/8"` |
| `/TLS=` | `acme` (Let's Encrypt), `files` |
| `/EMAIL=` | Email address for Let's Encrypt (optional) |
| `/CERT=`, `/KEY=` | Certificate and key files, given together |
| `/LIVEEDITORS=` | Any of `gridcraft,wordcraft,pdfcraft` (none) |
| `/SETUP=later` | Copy the program only |
| `/BRINGOVER=` | The folder of a zip install to bring over |
| `/BRINGOVERUSER=` | The Windows account of that install, checked against yours |

`/DATABASE`, `/ADDRESS`, `/PUBLIC`, `/PROXIES`, `/TLS`, `/EMAIL` and `/LIVEEDITORS` apply to a first setup only. On an upgrade, or a reinstall over kept data, they are ignored: only `/CERT` and `/KEY` act then.

A silent install takes no passwords, so it makes no administrator. Add one afterwards from an elevated PowerShell (it asks for the password):

```powershell
& "C:\Program Files\ShareCraft\sharecraft-server.exe" --settings "C:\ProgramData\ShareCraft\sharecraft.env" add-user --email you@example.com --name "Your Name" --admin
```

`/SETUP=later` copies the program, adds the Apps & features entry and prepares `C:\ProgramData\ShareCraft`, but installs no services and starts nothing. Run the installer again to finish. A silent install that uses a database you already have must use `/SETUP=later`, and you finish it by running the installer without `/S`: choose **A PostgreSQL I already have** (or pass `/DATABASE=existing` again), and it asks for the database password.

#### Bringing over a zip install

The installer can take over a ShareCraft that you installed from the zip package, keeping its database, files and settings.

- Sign in to Windows as the account that runs the old ShareCraft (it must be an administrator) and run the installer there. It looks for the install in that account's `%LOCALAPPDATA%\ShareCraft`; you can choose another folder, but only one directly in that account's Local AppData. A silent install needs `/BRINGOVER="<that folder>"`; without it, it sets up a new, empty ShareCraft.
- The old ShareCraft is stopped and its database and files are **copied**, not moved. The old folders are kept; delete them once you have checked the new install. Allow disk space for the copy.
- Its start-at-sign-in shortcut and Start-menu entry are moved aside (renamed to `.lnk.off`).
- The database must be from the same PostgreSQL major version as the installer carries.
- If the installer refuses at its checks, the old ShareCraft is left running as it was. If bringing over fails after stopping it has begun, nothing is brought over and it stays stopped: start it again from the Start menu.
- File-share libraries that have no stored share login are listed. They stop working until each has one.

### Linux

To be written; there is no Linux installer yet.

## Planned scope

ShareCraft is intended to bring together the core capabilities commonly associated with SharePoint:

- Team sites, communication sites, intranets, and departmental portals
- Document libraries with folders, metadata, version history, and collaborative access
- Real-time co-authoring and presence support for WordCraft, GridCraft, PdfCraft, SolidCraft, DeckCraft, and other compatible ThineCraft applications
- Lists for structured information, lightweight tracking, and shared operational records
- Pages, news, navigation, and reusable content for publishing internal information
- Search and discovery across sites, documents, lists, and people-related content
- Permissions, sharing controls, auditability, retention, and governance
- Workflow and integration points for processes built with other ThineCraft projects
- A platform on which specialized services can be built without defining ShareCraft around any one service

ShareCraft may support services such as ThineWedding, ThineMemorial, and ThineCapture, but those are applications built on top of the platform rather than ShareCraft's primary purpose.

> **Status:** Early development build. It is not a release and is not a SharePoint replacement yet. What works today: people sign in with ShareCraft accounts that an administrator creates, or, once an administrator has set it up, with Microsoft work accounts (Entra ID; not yet checked against a real Microsoft tenant). There are sites, libraries and lists. A library can also be connected to a GitHub repository, a file share, S3 storage or a SharePoint library, and can write changes back to it; several of these have not yet been checked against the real service. Plain-text documents are edited together in the browser. Spreadsheets, word documents, PDFs and 3D designs open in GridCraft, WordCraft, PdfCraft and SolidCraft, built from ThineCraft's forks, one person editing at a time unless live co-authoring is switched on for GridCraft, WordCraft or PdfCraft with `SHARECRAFT_LIVE_EDITORS` (off by default).
>
> The server answers on its own computer only, or serves other people in production mode, either behind a reverse proxy or tunnel that provides HTTPS, or serving HTTPS itself with your own certificate files or Let's Encrypt (not yet checked on a real public address). There is a Windows installer and a zip package (see [Install](#install)). [BUILDING.html](BUILDING.html) describes the limits and what has not been checked.
