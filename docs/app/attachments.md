---
description: Sending photos or any files with a prompt. Photos are shrunk on the phone and re-encoded on the bridge with every bit of metadata dropped; files go as they are. Either way the agent gets a file path.
sidebar:
  order: 6
sources:
  - crates/web/src/attach/mod.rs
  - crates/bridge/src/attachments/mod.rs
  - crates/bridge/src/attachments/image.rs
---

# Attachments

The composer's paperclip sends photos and files with a prompt: a
screenshot of an error, a whiteboard, a PDF datasheet, a log file, a CSV.
Nothing to configure.

```mermaid
sequenceDiagram
  autonumber
  participant P as Phone
  participant B as Bridge
  participant S as State dir (0600 files)
  participant A as Agent
  Note over P: photo: shrink to 2048 px · JPEG<br/>file: as it is
  P->>B: POST /v1/attachments (Idempotency-Key, Attachment-Name for a file)
  Note over B: photo: sniff · decode under limits · re-encode<br/>drop EXIF, GPS, XMP, ICC, comments<br/>file: make the name safe
  B->>S: store ID.jpg, ID.png or ID--NAME
  B-->>P: 201 {attachmentId, bytes, …}
  P->>B: POST /v1/actions prompt + attachments: [id]
  Note over B: id belongs to this device?<br/>audit (id, type, size)
  B->>A: "Attached image/file: @PATH", then the text
```

## Using it

1. Tap the paperclip and pick one or more photos or files (or take a photo,
   where the phone's picker offers the camera).
2. A photo shows its thumbnail, a file its name; the upload starts at once,
   while you type.
3. Send. The prompt waits for the upload, then goes through the
   [outbox](replies.md#the-outbox) like any other, naming the attachment by
   id, so a dead zone after the upload costs nothing.

The first prompt of a [new agent](new-agents.md) takes an attachment the
same way: the paperclip is beside the prompt in the **New agent** sheet, and
Start waits for the upload.

Up to ten attachments per message, picked together or a few at a time; each
has its own preview and remove button, and the agent gets them in the order
they were picked. They upload one after another, and Send waits for all of
them. If one fails, remove it to send the rest.

A photo this phone's browser can't decode (HEIC on some phones) goes as a
file, unshrunk.

## What the agent gets

The bridge types one line per attachment with the stored file's absolute
path, then your text. **Claude Code** gets it as an `@` mention, which
attaches an image to the message itself with no tool call or permission
prompt; a text file is read in, a PDF read page by page, and anything else
(a zip) is left to its tools. **Codex** gets the plain path and opens an
image with its `view_image` tool, anything else with its shell.

A file keeps its name, made safe (letters, digits, `.`, `-` and `_`; the
rest become `_`), so its extension tells the agent what it is. Its contents
are untrusted input to the agent like any web page it reads.

Nothing is written into the agent's repository, so attachments never show
in `git status`, and a hostile repository cannot redirect the bridge's
writes with a symlink.

## Privacy and limits

- A photo that is not really a JPEG, PNG or WebP is refused, whatever it
  claims to be. The pixels are encoded afresh: no camera metadata or
  location survives.
- A file is stored byte for byte: whatever metadata it carries (a PDF's
  author, a document's revision history) reaches the agent.
- 25 MiB per upload, 60 uploads per device per 10 minutes, at most 512
  stored at once.
- Each attachment is deleted 7 days after upload; a prompt naming it after
  that is refused, and the phone says to attach it again.
- Prompts with attachments are refused from the car.
- There is no way to read an attachment back over the API.

Status codes and details: [Deploy › Attachments](../deploy.md#attachments).
