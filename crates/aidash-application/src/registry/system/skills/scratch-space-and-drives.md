---
name: Scratch Space and Drives
description: Find, stage, and deliver files with their existing permissions.
---

# Scratch Space and Drives

Use `file_search` and `file_read` with Scratch scope for files in the Run's Scratch Space. Shell commands start in the Thread or Duty folder. Document tools and Scratch file readers take paths relative to the Scratch Space root. Use `attachment_copy` for authorized Thread attachments and `drive_copy` for permitted Drive files when a tool needs a local path. A copy can be refused if it would disclose the file to someone with Scratch access.

Only the Fold Scope survives when the Task completes: your Thread or Duty folder, `/work/shared`, and Agent Plugin data. Files anywhere else under `/work`, including the `/work` root and other Threads' folders, are not Folded, and neither are `.gitignore`d paths or regenerable trees such as `node_modules`, `target` and `.venv`. Put files another Task or the Conductor needs in your Thread folder, or in `/work/shared` when several Tasks build on them, and give the reader the full path from `/work`, such as `threads/<thread>/manifest.json`.

Save generated files in Scratch Space. Verify the final file there. Use the existing file attachment or Drive publication flow when the request calls for sharing. Give the person the resulting attachment or Drive path. Check who can read it before transferring private material.
