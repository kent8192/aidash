# Validate a Plugin for a Workspace

A Plugin can come from the Marketplace, GitHub, or an immutable Artifact
version. A Marketplace listing grants no access. Use the same validation
for all three sources.

1. Select the intended Workspace. Inspect the package manifest, required
   Skills, MCP servers, and dependencies. Record the exact version and
   digest. For an Artifact source, supply `artifact_id` and `version` in
   the `source` object when saving the Plugin.

   ```json
   {
     "source": {
       "kind": "artifact",
       "artifact_id": "8c2660f4-b9ff-4163-823d-6be475c283fc",
       "version": 4
     }
   }
   ```

2. Test that version with `POST /api/workspaces/{ws}/plugins/{id}/test`.
   Run the package loader, read the required Skills, and exercise the
   required local and remote MCP tools in isolation. Record handshakes,
   calls, results, and skipped components. A skipped required component
   fails workflow validation. Testing publishes nothing externally.
3. Inspect the [Connection scope](egress.md). Ensure the test cannot
   reveal credentials or reach unapproved destinations. A passing test
   or accepted Task cannot enable the Plugin.
4. A person must explicitly save and enable the Plugin. The collection
   endpoint is `POST /api/workspaces/{ws}/plugins`. Activation uses
   `POST /api/workspaces/{ws}/plugins/{id}/enable`. Pin the exact
   version and dependencies in the Agent version.

Plugin data stays private to the Run by default. If persistence is
enabled, read and write `/api/workspaces/{ws}/plugin-data/{agent_id}/{plugin_id}`.
Send `expected_version` on each write. When two Runs save from the same
version, require one conflict and reread before deciding how to proceed.
A Scratch checkpoint cannot publish Plugin data.

See [ADR 0289](../adr/0289-connections-and-plugins-use-workspace-access.md).
