# ShareCraft

Website: [share.thinecraft.io](https://share.thinecraft.io)

To build and run the current development build, and for what it does and does not do, see [BUILDING.html](BUILDING.html). It needs a PostgreSQL database. In development the settings come from `.env` (copied from `.env.example`); an installation can use a settings file instead, written by `sharecraft-server setup` and named with `--settings`. The four file editors, where each fork comes from, and what has been checked are described in [editors.html](editors.html).

ShareCraft is the planned open-source SharePoint alternative in the ThineCraft family. Its purpose is to provide a shared workspace for organizations to create intranet sites, team portals, knowledge bases, and other collaborative content experiences.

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
> The server answers on its own computer only, or serves other people in production mode, either behind a reverse proxy or tunnel that provides HTTPS, or serving HTTPS itself with your own certificate files or Let's Encrypt (not yet checked on a real public address). There is a Windows zip package ([packaging/windows/README.html](packaging/windows/README.html)). [BUILDING.html](BUILDING.html) describes the limits and what has not been checked.
