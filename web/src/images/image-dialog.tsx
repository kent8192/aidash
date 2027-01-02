import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { refreshRegistry, registry } from "../api/queries";
import { FormFooter, onSubmit } from "../components/form";
import { Check, formClass, Group, Hint } from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { useTenant } from "../tenants/context";
import { Field, Modal, useCopy } from "../ui";
import { imageCopy } from "./copy";

export const ImageDialog = ({ close }: { close: () => void }) => {
  const copy = useCopy(imageCopy);
  const client = useQueryClient();
  const { tenant, workspaces } = useTenant();
  const connections = useQuery(registry.connections(tenant.id));
  const [name, setName] = useState("");
  const [reference, setReference] = useState("");
  const [connectionId, setConnectionId] = useState("");
  const [username, setUsername] = useState("");
  const [approveFor, setApproveFor] = useState<string[]>([]);

  const importConnections = (connections.data ?? []).filter(
    (conn) =>
      conn.state === "active" &&
      conn.operations.length === 1 &&
      conn.operations[0] === "image_import",
  );

  const register = useMutation({
    mutationFn: () =>
      api.images.register(tenant.id, {
        name: name.trim(),
        reference: reference.trim(),
        ...(connectionId ? { connection_id: connectionId } : {}),
        ...(username.trim() ? { username: username.trim() } : {}),
        ...(tenant.kind === "personal" && approveFor.length > 0
          ? { approve_for: approveFor }
          : {}),
      }),
    onSuccess: async () => {
      close();
      await refreshRegistry(client, tenant.id, "images");
    },
  });

  const toggleWs = (id: string, checked: boolean) => {
    setApproveFor((prev) =>
      checked ? [...prev, id] : prev.filter((item) => item !== id),
    );
  };

  return (
    <Modal title={copy.registerTitle} close={close} wide>
      <form className={formClass} onSubmit={onSubmit(() => register.mutate())}>
        <Hint>{copy.registerHint}</Hint>
        <Field label={copy.nameLabel} hint={copy.nameHint}>
          <Input
            name="name"
            required
            maxLength={63}
            pattern="[a-z0-9][a-z0-9._-]*"
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="python-ml"
          />
        </Field>
        <Field label={copy.referenceLabel} hint={copy.referenceHint}>
          <Input
            name="reference"
            required
            value={reference}
            onChange={(e) => setReference(e.target.value)}
            placeholder="ghcr.io/org/python-ml:1.4"
          />
        </Field>
        <Field label={copy.connectionLabel} hint={copy.connectionHint}>
          <NativeSelect
            name="connection_id"
            value={connectionId}
            onChange={(e) => setConnectionId(e.target.value)}
          >
            <option value="">{copy.connectionNone}</option>
            {importConnections.map((conn) => (
              <option key={conn.id} value={conn.id}>
                {conn.name} ({conn.destinations.join(", ")})
              </option>
            ))}
          </NativeSelect>
        </Field>
        {connectionId && (
          <Field label={copy.usernameLabel} hint={copy.usernameHint}>
            <Input
              name="username"
              value={username}
              onChange={(e) => setUsername(e.target.value)}
              autoComplete="off"
            />
          </Field>
        )}
        {tenant.kind === "personal" && workspaces.length > 0 && (
          <Group legend={copy.approveForLabel}>
            <div className="grid gap-2 sm:grid-cols-2">
              {workspaces.map((ws) => (
                <Check
                  key={ws.id}
                  name="approve_for"
                  value={ws.id}
                  checked={approveFor.includes(ws.id)}
                  onChange={(e) => toggleWs(ws.id, e.target.checked)}
                >
                  {ws.label}
                </Check>
              ))}
            </div>
          </Group>
        )}
        <FormFooter
          label={copy.registerAction}
          pending={register.isPending}
          disabled={!name.trim() || !reference.trim()}
          error={register.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
