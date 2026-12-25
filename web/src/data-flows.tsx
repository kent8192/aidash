import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import {
  Alert,
  Disclosure,
  Hint,
  Loading,
  Notice,
} from "./components/patterns";
import { Badge } from "./components/ui/badge";
import { Button } from "./components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "./components/ui/dialog";
import { NativeSelect } from "./components/ui/native-select";
import { apiFetch, ApiError } from "./transport";
import { useI18n } from "./ui";
import {
  dataFlowsCopy,
  destinationName,
  sourceName,
  type DataFlowState,
  type FlowSourceState,
  type ScriptDataFlows,
} from "./data-flows-model";

type Decision = { flow: DataFlowState; source: FlowSourceState };

function message(error: unknown): string {
  return error instanceof ApiError || error instanceof Error
    ? error.message
    : String(error);
}

/**
 * What a Script tool version may send past its Node, one decision for each
 * source and destination (#1657 d7, #1868 d16). Everybody sees it; only a
 * Tenant Administrator decides.
 */
export function DataFlows({
  toolId,
  version,
}: {
  toolId: string;
  version: string;
}) {
  const { locale } = useI18n();
  const copy = dataFlowsCopy[locale];
  const client = useQueryClient();
  const [node, setNode] = useState("");
  const [asked, setAsked] = useState<Decision | null>(null);
  const path = `/api/registry/${encodeURIComponent(toolId)}/${encodeURIComponent(version)}/script/data-flows`;
  const key = ["data-flows", toolId, version, node];
  const flows = useQuery({
    queryKey: key,
    queryFn: () =>
      apiFetch<ScriptDataFlows>(
        node ? `${path}?node=${encodeURIComponent(node)}` : path,
      ),
    retry: false,
  });
  const decide = useMutation({
    mutationFn: ({
      flow,
      source,
      approved,
    }: Decision & { approved: boolean }) =>
      apiFetch<void>(path, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          node: flows.data?.node,
          to: flow.to,
          source: source.source,
          approved,
        }),
      }),
    onSuccess: async () => {
      await client.invalidateQueries({
        queryKey: ["data-flows", toolId, version],
      });
      setAsked(null);
    },
  });

  if (flows.isPending) return <Loading>{copy.loading}</Loading>;
  if (flows.isError)
    return (
      <Alert retry={() => void flows.refetch()}>{message(flows.error)}</Alert>
    );
  const data = flows.data;
  if (data.flows.length === 0) return null;
  const nodeLabel =
    data.nodes.find((candidate) => candidate.name === data.node)?.label ??
    data.node;

  return (
    <section
      aria-label={`${copy.title}: ${toolId}`}
      className="grid min-w-0 gap-3 rounded-md border border-border bg-surface px-3 py-2.5"
    >
      <div className="flex min-w-0 flex-wrap items-center justify-between gap-2">
        <h4 className="text-xs font-semibold text-foreground">
          {copy.title}{" "}
          <span className="font-mono font-normal text-faint">{toolId}</span>
        </h4>
        {data.nodes.length > 1 && (
          <label className="flex items-center gap-2 text-xs text-muted-foreground">
            {copy.runsIn}
            <NativeSelect
              value={data.node}
              disabled={decide.isPending}
              onChange={(event) => setNode(event.target.value)}
            >
              {data.nodes.map((candidate) => (
                <option key={candidate.name} value={candidate.name}>
                  {candidate.label}
                </option>
              ))}
            </NativeSelect>
          </label>
        )}
      </div>
      <Hint>{copy.explain.replace("{node}", nodeLabel)}</Hint>
      {!data.may_approve && <Notice tone="info">{copy.onlyAdmins}</Notice>}
      {decide.isError && asked === null && (
        <Alert>{message(decide.error)}</Alert>
      )}
      <ul className="grid min-w-0 gap-3">
        {data.flows.map((flow) => (
          <li
            key={flow.to}
            className="grid min-w-0 gap-2 border-t border-border pt-2.5"
          >
            <div className="flex min-w-0 flex-wrap items-center gap-2">
              <span className="text-xs font-medium text-foreground">
                {destinationName(flow.to, copy)}
              </span>
              {flow.read.map((effect) => (
                <Badge key={effect} tone="neutral" className="font-mono">
                  {effect}
                </Badge>
              ))}
              {flow.coverage === "complete" && (
                <Badge tone="brand">{copy.complete}</Badge>
              )}
            </div>
            <Readers flow={flow} copy={copy} />
            {!flow.destination_exists && (
              <Notice tone="warning">{copy.noCollection}</Notice>
            )}
            {flow.sources.length === 0 ? (
              <Hint>{copy.noSources}</Hint>
            ) : (
              <ul className="grid min-w-0 gap-1.5">
                {flow.sources.map((source) => (
                  <li
                    key={source.source}
                    className="flex min-w-0 flex-wrap items-center justify-between gap-2"
                  >
                    <span className="flex min-w-0 flex-wrap items-center gap-2 text-xs text-foreground">
                      {sourceName(source, copy)}
                      <Badge tone={source.approved ? "success" : "neutral"}>
                        {source.approved ? copy.approved : copy.notApproved}
                      </Badge>
                      {source.approved && (
                        <span className="text-faint">
                          {source.approved_by}
                          {source.approved_at &&
                            ` · ${new Date(source.approved_at).toLocaleString(locale)}`}
                        </span>
                      )}
                    </span>
                    {data.may_approve &&
                      (source.approved ? (
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          disabled={decide.isPending}
                          aria-label={copy.withdrawLabel
                            .replace("{source}", sourceName(source, copy))
                            .replace("{to}", destinationName(flow.to, copy))}
                          onClick={() =>
                            decide.mutate({ flow, source, approved: false })
                          }
                        >
                          {copy.withdraw}
                        </Button>
                      ) : (
                        <Button
                          type="button"
                          size="sm"
                          disabled={
                            decide.isPending || !flow.destination_exists
                          }
                          aria-label={copy.approveLabel
                            .replace("{source}", sourceName(source, copy))
                            .replace("{to}", destinationName(flow.to, copy))}
                          onClick={() => {
                            decide.reset();
                            setAsked({ flow, source });
                          }}
                        >
                          {copy.approve}
                        </Button>
                      ))}
                  </li>
                ))}
              </ul>
            )}
          </li>
        ))}
      </ul>
      <Dialog
        open={asked !== null}
        onOpenChange={(open) => {
          if (!open && !decide.isPending) setAsked(null);
        }}
      >
        {asked && (
          <DialogContent>
            <DialogHeader>
              <DialogTitle>{copy.confirmTitle}</DialogTitle>
              <DialogDescription>
                {copy.confirm
                  .replace("{tool}", `${toolId}@${version}`)
                  .replace("{source}", sourceName(asked.source, copy))
                  .replace("{read}", asked.flow.read.join(", "))
                  .replace("{to}", destinationName(asked.flow.to, copy))}
              </DialogDescription>
            </DialogHeader>
            <Readers flow={asked.flow} copy={copy} open />
            {asked.flow.readers.kind === "people" && (
              <Notice tone="warning">{copy.published}</Notice>
            )}
            {decide.isError && <Alert>{message(decide.error)}</Alert>}
            <DialogFooter>
              <Button
                type="button"
                variant="outline"
                disabled={decide.isPending}
                onClick={() => setAsked(null)}
              >
                {copy.cancel}
              </Button>
              <Button
                type="button"
                disabled={decide.isPending}
                onClick={() => decide.mutate({ ...asked, approved: true })}
              >
                {copy.approve}
              </Button>
            </DialogFooter>
          </DialogContent>
        )}
      </Dialog>
    </section>
  );
}

function Readers({
  flow,
  copy,
  open = false,
}: {
  flow: DataFlowState;
  copy: (typeof dataFlowsCopy)["ja-JP"];
  open?: boolean;
}) {
  if (flow.readers.kind === "requester")
    return <Hint>{copy.readerRequester}</Hint>;
  const people = flow.readers.people.map(
    (person) => person.display_name ?? person.subject,
  );
  const summary = copy.readerPeople.replace("{count}", String(people.length));
  if (open)
    return (
      <p className="text-xs text-muted-foreground">
        {summary}: {people.join(", ")}
      </p>
    );
  return (
    <Disclosure summary={summary}>
      <p className="text-xs text-muted-foreground">{people.join(", ")}</p>
    </Disclosure>
  );
}
