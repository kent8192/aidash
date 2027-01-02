import { useState } from "react";
import { Alert, Group } from "../components/patterns";
import { FormFooter, onSubmit } from "../components/form";
import { Button } from "../components/ui/button";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { Field, useCopy } from "../ui";
import { useWorkspace } from "./context";
import { workspaceCopy } from "./copy";
import {
  isHost,
  modeOf,
  networkModes,
  networkOf,
  packageRegistries,
  parseHosts,
  sameNetwork,
  type NetworkMode,
} from "./network";
import { useWorkspaceUpdate } from "./use-update";

/** Where sandboxed tools and agents may connect to. */
export const NetworkForm = () => {
  const copy = useCopy(workspaceCopy);
  const { workspace } = useWorkspace();
  const update = useWorkspaceUpdate(workspace);
  const [mode, setMode] = useState(modeOf(workspace.network));
  const [text, setText] = useState(workspace.network.hosts.join("\n"));
  const [problem, setProblem] = useState<string>();
  const network = networkOf(mode, text);
  const edit = (next: string) => {
    setText(next);
    setProblem(undefined);
  };
  const save = () => {
    const wrong = network.hosts.find((host) => !isHost(host));
    if (wrong) return setProblem(copy.networkInvalidHost(wrong));
    if (mode === "allowlist" && network.hosts.length === 0)
      return setProblem(copy.networkNoHosts);
    update.mutate({ network });
  };
  return (
    <form onSubmit={onSubmit(save)}>
      <Group legend={copy.network}>
        <Field label={copy.networkPolicy} hint={copy.networkPolicyHint}>
          <NativeSelect
            value={mode}
            onChange={(event) => {
              setMode(event.target.value as NetworkMode);
              setProblem(undefined);
            }}
          >
            {networkModes.map((entry) => (
              <option key={entry} value={entry}>
                {copy.networkModes[entry]}
              </option>
            ))}
          </NativeSelect>
        </Field>
        {mode === "allowlist" && (
          <>
            <Field label={copy.networkHosts} hint={copy.networkHostsHint}>
              <Textarea
                rows={6}
                spellCheck={false}
                autoCapitalize="none"
                className="font-mono"
                value={text}
                onChange={(event) => edit(event.target.value)}
              />
            </Field>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="justify-self-start"
              onClick={() =>
                edit(
                  [
                    ...new Set([...parseHosts(text), ...packageRegistries]),
                  ].join("\n"),
                )
              }
            >
              {copy.networkPreset}
            </Button>
          </>
        )}
        {problem && <Alert>{problem}</Alert>}
        <FormFooter
          label={copy.save}
          pending={update.isPending}
          disabled={
            mode !== "allowlist" && sameNetwork(network, workspace.network)
          }
          error={update.error}
        />
      </Group>
    </form>
  );
};
