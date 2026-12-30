import { Input } from "../components/ui/input";
import { panelClass } from "./display";
import {
  Alert,
  Facts,
  Hint,
  Loading,
  inlineFormClass,
} from "../components/patterns";
import { AgentBindings, type BindingConfiguration } from "../agent-bindings";
import { Button } from "../components/ui/button";
import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { useRef, useState } from "react";
import { Field, useI18n } from "../ui";
import { apiFetch } from "../transport";
import { post, saveFile } from "./client";
import { uploadFile } from "../uploads";
import {
  pagesWithoutTextNotice,
  skippedPagesNotice,
} from "./reference-folder-model";
export type ReferenceBinding = {
  reference_id: string;
  digest: string;
  path: string;
};
export type CoreConfiguration = BindingConfiguration;
export const emptyCore: CoreConfiguration = {
  bindings: [],
  remove_default: [],
};
export function CapabilityConfiguration({
  value,
  change,
  node,
  entries,
  coordinator = false,
  policy,
}: {
  privateReferences?: boolean;
  value: CoreConfiguration;
  change: (v: CoreConfiguration) => void;
  node?: string;
  coordinator?: boolean;
  policy?: Parameters<typeof AgentBindings>[0]["policy"];
  entries?: Parameters<typeof AgentBindings>[0]["entries"];
}) {
  const query = useQuery({
    queryKey: ["binding-definitions"],
    queryFn: ({ signal }) =>
      apiFetch<NonNullable<Parameters<typeof AgentBindings>[0]["entries"]>>(
        "/api/registry",
        { signal },
      ),
    enabled: !entries,
    retry: false,
  });
  return (
    <AgentBindings
      value={value}
      change={change}
      entries={entries ?? query.data}
      node={node}
      coordinator={coordinator}
      policy={policy}
    />
  );
}
type Reference = Omit<ReferenceBinding, "path"> & {
  name: string;
  state: string;
  revision: number;
  uploaded_bytes: number;
  extraction_state?: string;
  pages_without_text?: number[];
  skipped_pages?: number[];
  extraction_reason?: string | null;
  extraction_attempt?: number | null;
  page_count?: number | null;
};
export function OriginalReferences({
  attached = [],
  onAttach,
  onDetach,
}: {
  attached?: ReferenceBinding[];
  onAttach?: (reference: ReferenceBinding) => void;
  onDetach?: (id: string) => void;
}) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const query = useInfiniteQuery({
    queryKey: ["core-references"],
    initialPageParam: "",
    queryFn: ({ pageParam, signal }) =>
      apiFetch<{ items: Reference[]; next_cursor: string | null }>(
        `/api/references${pageParam ? `?cursor=${pageParam}` : ""}`,
        { signal },
      ),
    getNextPageParam: (p) => p.next_cursor ?? undefined,
    refetchInterval: 2000,
    retry: false,
  });
  const references = query.data?.pages.flatMap((p) => p.items ?? []) ?? [];
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const generation = useRef(0);
  const refresh = async () => {
    await query.refetch();
  };
  return (
    <section className={panelClass}>
      <h2>{ja ? "参照資料の原本" : "Original references"}</h2>
      <p>
        {ja
          ? "原本は非公開で保存されます。テキストはそのまま Agent が読み、PDF・Word・PowerPoint・Excel は文字を抽出します。抽出に失敗した資料もダウンロードできます。"
          : "Originals are private and remain downloadable when extraction fails."}
      </p>
      <Field
        label={
          ja
            ? "PDF・Word・PowerPoint・Excel・テキストを追加"
            : "Add PDF, Word, PowerPoint, Excel or text"
        }
      >
        <Input
          type="file"
          accept=".pdf,.docx,.pptx,.xlsx,.txt,.md,.csv"
          disabled={busy}
          onChange={async (e) => {
            const file = e.target.files?.[0];
            e.target.value = "";
            if (!file) return;
            const current = ++generation.current;
            setBusy(true);
            setError("");
            try {
              if (file.size === 0)
                throw new Error(
                  ja
                    ? "空のファイルは追加できません。"
                    : "An empty file cannot be added.",
                );
              // Any size goes in resumable parts (tus 1.0); the server checks
              // its SHA-256 and makes the finished upload a Reference file.
              const upload_id = await uploadFile(file);
              await post("/references", { upload_id });
              if (current === generation.current) await query.refetch();
            } catch (e) {
              setError(String(e));
            } finally {
              setBusy(false);
            }
          }}
        />
      </Field>
      <Hint>
        {ja
          ? "資料に埋め込まれた秘密情報は自動除去されません。抽出結果と利用する Agent を確認してください。"
          : "Embedded secrets are not automatically removed. Check the extraction result and the Agent receiving the reference."}
      </Hint>
      {busy && <Loading>{ja ? "アップロード中…" : "Uploading…"}</Loading>}
      {error && <Alert>{error}</Alert>}
      {query.isError && <Alert>{query.error.message}</Alert>}
      {query.hasNextPage && (
        <Button
          variant="outline"
          type="button"
          onClick={() => void query.fetchNextPage()}
        >
          {ja ? "さらに表示" : "Load more"}
        </Button>
      )}
      {references.map((r) => (
        <article key={r.reference_id}>
          <h3>{r.name}</h3>
          <Hint role="status">
            {r.state} · {r.extraction_state}
          </Hint>
          {pagesWithoutTextNotice(r.pages_without_text, r.page_count, ja) && (
            <Hint role="status">
              {pagesWithoutTextNotice(r.pages_without_text, r.page_count, ja)}
            </Hint>
          )}
          {r.extraction_attempt && (
            <Hint role="status">
              {ja
                ? `読み取りをやり直しています（${r.extraction_attempt}/3）`
                : `Reading the document again (${r.extraction_attempt}/3)`}
            </Hint>
          )}
          {r.extraction_reason && (
            <Hint role="status">{r.extraction_reason}</Hint>
          )}
          {skippedPagesNotice(r.skipped_pages, ja) && (
            <Hint role="status">{skippedPagesNotice(r.skipped_pages, ja)}</Hint>
          )}
          <Facts
            items={[
              ["ID", r.reference_id, true],
              ["SHA-256", r.digest, true],
            ]}
          />
          <div className={inlineFormClass}>
            {onAttach &&
              (attached.some((a) => a.reference_id === r.reference_id) ? (
                <Button
                  variant="outline"
                  type="button"
                  onClick={() => onDetach?.(r.reference_id)}
                >
                  {ja ? "この Agent から取り外す" : "Detach from this Agent"}
                </Button>
              ) : (
                <Button
                  variant="outline"
                  type="button"
                  disabled={r.state !== "ready"}
                  onClick={() =>
                    onAttach({
                      reference_id: r.reference_id,
                      digest: r.digest,
                      path: r.name,
                    })
                  }
                >
                  {ja ? "この Agent に追加" : "Attach to this Agent"}
                </Button>
              ))}
            <Button
              variant="outline"
              type="button"
              onClick={() => void refresh().catch((e) => setError(String(e)))}
            >
              {ja ? "抽出状態を更新" : "Refresh extraction"}
            </Button>
            <Button
              variant="outline"
              type="button"
              onClick={() =>
                void saveFile(`/references/${r.reference_id}/download`).catch(
                  (e) => setError(String(e)),
                )
              }
            >
              {ja ? "原本をダウンロード" : "Download original"}
            </Button>
            <Button
              variant="outline"
              type="button"
              onClick={async () => {
                try {
                  await post(`/references/${r.reference_id}/revoke`, {
                    expected_revision: r.revision,
                  });
                  await query.refetch();
                } catch (e) {
                  setError(String(e));
                }
              }}
            >
              {ja ? "利用を取り消して原本を削除" : "Revoke and delete original"}
            </Button>
          </div>
        </article>
      ))}
    </section>
  );
}
