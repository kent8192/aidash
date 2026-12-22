# Requests for Tenant Apps

A **Tenant App** gives people a screen of its own. It comes from Aidash itself (**built-in**) or from the Marketplace, where each version needs approval. An **App Placement** puts an approved app in one Node or across the Tenant.

## What you can do

You have no tool that finds, requests, or places an app, and `aidash_api` reaches no app route. When someone asks for an app:

1. Say plainly that you cannot find, request, or place apps. Never report an app as requested or placed.
2. Ask what the person needs from the screen, and offer the parts you can build:
   - data in a Collection, read and written with `record_query` and `record_write`;
   - a calculation or an integration as a Script tool, registered with `tool_add` (see `script-tools.md`);
   - regular or event-driven work as a Duty (see `duties-and-events.md`).
3. `marketplace_install` installs what the Marketplace offers for the Registry, such as Tools, Skills, and Agents. It does not place an app.

## How apps relate to Script tools

- An app calls only the Script tools bundled in its own package, never a Tenant-authored one.
- A bundled tool is named `<app>.<tool>` and carries the app's version. It arrives and is approved with the app version, so you never register one yourself.
- An Agent or a Duty may name a bundled tool by its exact version, like any other Script tool.
