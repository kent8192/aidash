import { useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "./components/ui/tabs";
import {
  Alert,
  Check,
  Disclosure,
  Facts,
  Hint,
  Loading,
  Pager,
  RowList,
  StateBadge,
  inlineFormClass,
} from "./components/patterns";
import { apiFetch } from "./transport";
import { Field, JsonView, Panel, type StatusTone, useI18n } from "./ui";

const RECORD_PAGE_SIZE = 20;
const HISTORY_PAGE_SIZE = 25;

type FieldValueTypeGql = "TEXT" | "NUMBER" | "INTEGER" | "BOOLEAN" | "DATETIME";

type RuleKindGql = "UNIQUE" | "REQUIRED" | "TYPE" | "REFERENCE";

type ChangeKindGql = "INSERTED" | "UPDATED" | "DELETED" | "RESTORED";

type GraphQLErrorItem = {
  message: string;
  extensions?: { code?: string; details?: unknown };
};

type GraphQLResponse<T> = {
  data?: T;
  errors?: GraphQLErrorItem[];
};

type CollectionRuleObject = {
  id: string;
  collectionId: string;
  fieldPath: string;
  kind: RuleKindGql;
  valueType: FieldValueTypeGql | null;
  targetCollectionId: string | null;
  targetCollectionName: string | null;
  createdBy: string;
  createdAt: string;
};

type CollectionObject = {
  id: string;
  node: string;
  name: string;
  retentionDays: number | null;
  createdBy: string;
  createdAt: string;
  deletedAt: string | null;
  deletedBy: string | null;
  purgeAfter: string | null;
  rules: CollectionRuleObject[];
};

type RuleViolationObject = {
  recordId: string;
  ruleId: string;
  fieldPath: string;
  ruleKind: string;
  message: string;
};

type RecordObject = {
  id: string;
  collectionId: string;
  version: number;
  data: unknown;
  createdBy: string;
  createdAt: string;
  updatedBy: string;
  updatedAt: string;
  deletedAt: string | null;
  deletedBy: string | null;
  purgeAfter: string | null;
};

type RecordPageObject = {
  records: RecordObject[];
  total: number;
  limit: number;
  offset: number;
  references: unknown;
};

type WriteProvenanceObject = {
  changedBy: string;
  changedAt: string;
  runId: string | null;
  appVersionId: string | null;
  scriptToolVersion: string | null;
  causeEventId: string | null;
};

type RecordVersionObject = {
  id: string;
  recordId: string;
  collectionId: string;
  version: number;
  changeKind: ChangeKindGql;
  data: unknown;
  changedFields: string[];
  provenance: WriteProvenanceObject;
  evidence: unknown;
};

type RecordWriteResultObject = {
  record: RecordObject;
  version: number;
  changedFields: string[];
};

type DetailTab = "records" | "history" | "rules";

const RULE_KINDS: readonly RuleKindGql[] = [
  "REQUIRED",
  "UNIQUE",
  "TYPE",
  "REFERENCE",
];

const VALUE_TYPES: readonly FieldValueTypeGql[] = [
  "TEXT",
  "NUMBER",
  "INTEGER",
  "BOOLEAN",
  "DATETIME",
];

const CHANGE_KIND_TONES: Record<ChangeKindGql, StatusTone> = {
  INSERTED: "success",
  UPDATED: "brand",
  DELETED: "danger",
  RESTORED: "warning",
};

const COLLECTION_FIELDS = `
  id
  node
  name
  retentionDays
  createdBy
  createdAt
  deletedAt
  deletedBy
  purgeAfter
  rules {
    id
    collectionId
    fieldPath
    kind
    valueType
    targetCollectionId
    targetCollectionName
    createdBy
    createdAt
  }
`;

const COLLECTIONS_QUERY = `
  query NodeCollections($node: String!, $includeDeleted: Boolean = false) {
    collections(node: $node, includeDeleted: $includeDeleted) {
      ${COLLECTION_FIELDS}
    }
  }
`;

const COLLECTION_VIOLATIONS_QUERY = `
  query CollectionRuleViolations($node: String!, $collectionId: ID) {
    collectionRuleViolations(node: $node, collectionId: $collectionId) {
      recordId
      ruleId
      fieldPath
      ruleKind
      message
    }
  }
`;

const RECORDS_QUERY = `
  query CollectionRecords(
    $node: String!
    $collectionId: ID
    $limit: Int
    $offset: Int
    $includeDeleted: Boolean = false
  ) {
    records(
      node: $node
      collectionId: $collectionId
      limit: $limit
      offset: $offset
      includeDeleted: $includeDeleted
    ) {
      records {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
        deletedAt
        deletedBy
        purgeAfter
      }
      total
      limit
      offset
      references
    }
  }
`;

const RECORD_VERSIONS_QUERY = `
  query RecordVersions(
    $node: String!
    $collectionId: ID
    $recordId: ID!
    $limit: Int
    $offset: Int
  ) {
    recordVersions(
      node: $node
      collectionId: $collectionId
      recordId: $recordId
      limit: $limit
      offset: $offset
    ) {
      id
      recordId
      collectionId
      version
      changeKind
      data
      changedFields
      provenance {
        changedBy
        changedAt
        runId
        appVersionId
        scriptToolVersion
        causeEventId
      }
      evidence
    }
  }
`;

const CREATE_COLLECTION_MUTATION = `
  mutation CreateCollection($node: String!, $name: String!, $retentionDays: Int) {
    createCollection(node: $node, name: $name, retentionDays: $retentionDays) {
      ${COLLECTION_FIELDS}
    }
  }
`;

const DELETE_COLLECTION_MUTATION = `
  mutation DeleteCollection($node: String!, $id: ID) {
    deleteCollection(node: $node, id: $id) {
      id
      deletedAt
      purgeAfter
    }
  }
`;

const RESTORE_COLLECTION_MUTATION = `
  mutation RestoreCollection($node: String!, $id: ID!) {
    restoreCollection(node: $node, id: $id) {
      id
      name
      deletedAt
    }
  }
`;

const SET_COLLECTION_RULE_MUTATION = `
  mutation SetCollectionRule(
    $node: String!
    $collectionId: ID
    $fieldPath: String!
    $ruleKind: RuleKindGql!
    $valueType: FieldValueTypeGql
    $targetCollectionId: ID
  ) {
    setCollectionRule(
      node: $node
      collectionId: $collectionId
      fieldPath: $fieldPath
      ruleKind: $ruleKind
      valueType: $valueType
      targetCollectionId: $targetCollectionId
    ) {
      id
      collectionId
      fieldPath
      kind
      valueType
      targetCollectionId
      targetCollectionName
      createdBy
      createdAt
    }
  }
`;

const REMOVE_COLLECTION_RULE_MUTATION = `
  mutation RemoveCollectionRule($node: String!, $collectionId: ID, $ruleId: ID!) {
    removeCollectionRule(node: $node, collectionId: $collectionId, ruleId: $ruleId)
  }
`;

const RESTORE_RECORD_MUTATION = `
  mutation RestoreRecord($node: String!, $collectionId: ID, $id: ID!) {
    restoreRecord(node: $node, collectionId: $collectionId, id: $id) {
      record {
        id
        collectionId
        version
        deletedAt
        purgeAfter
      }
      version
      changedFields
    }
  }
`;

class GraphQLRequestError extends Error {
  readonly code?: string;
  readonly details?: unknown;
  constructor(message: string, code?: string, details?: unknown) {
    super(message);
    this.code = code;
    this.details = details;
  }
}

function formatErrorDetails(details: unknown): string {
  if (details === undefined || details === null) return "";
  if (typeof details === "string") return details;
  if (Array.isArray(details)) {
    if (details.length === 0) return "";
    return details
      .map((item) =>
        item && typeof item === "object" ? JSON.stringify(item) : String(item),
      )
      .join(", ");
  }
  if (typeof details === "object") {
    if (Object.keys(details).length === 0) return "";
    return JSON.stringify(details);
  }
  return String(details);
}

function formatGraphQLError(error: GraphQLErrorItem): string {
  const code = error.extensions?.code;
  const header = code ? `${code}: ${error.message}` : error.message;
  const details = formatErrorDetails(error.extensions?.details);
  return details ? `${header} (${details})` : header;
}

async function appGraphQL<T>(
  query: string,
  variables: Record<string, unknown>,
  signal?: AbortSignal,
): Promise<T> {
  const payload = await apiFetch<GraphQLResponse<T>>("/api/app", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ query, variables }),
    signal,
  });
  if (payload?.errors?.length) {
    const first = payload.errors[0];
    throw new GraphQLRequestError(
      payload.errors.map(formatGraphQLError).join("; "),
      first.extensions?.code,
      first.extensions?.details,
    );
  }
  if (!payload || payload.data === undefined) {
    throw new GraphQLRequestError("Empty GraphQL response");
  }
  return payload.data;
}

function formatTimestamp(value: string, locale: string): string {
  const parsed = new Date(value);
  return Number.isNaN(parsed.getTime()) ? value : parsed.toLocaleString(locale);
}

function interpolate(
  template: string,
  values: Record<string, string | number>,
): string {
  let result = template;
  for (const [key, value] of Object.entries(values)) {
    result = result.replace(`{${key}}`, String(value));
  }
  return result;
}

/** Settings -> Nodes Data section (#1655 Decisions 19 & 26 / Q13 A).
 *  Lists versioned Collections, read-only Records with pagination and history
 *  provenance, and admin-only lifecycle & rule management via `POST /api/app`.
 *  Manual JSON Record editing is intentionally excluded here (#1658 owns it). */
export function NodeData({
  node,
  canAdminister,
}: {
  node: string;
  canAdminister: boolean;
}) {
  const { t, locale } = useI18n();
  const client = useQueryClient();

  const [selectedCollectionId, setSelectedCollectionId] = useState<
    string | null
  >(null);
  const [detailTab, setDetailTab] = useState<DetailTab>("records");
  const [recordOffset, setRecordOffset] = useState(0);
  const [showDeletedRecords, setShowDeletedRecords] = useState(false);
  const [selectedRecordId, setSelectedRecordId] = useState<string | null>(null);
  const [historyOffset, setHistoryOffset] = useState(0);

  const [newCollectionName, setNewCollectionName] = useState("");
  const [newRetentionDays, setNewRetentionDays] = useState("");

  const [ruleFieldPath, setRuleFieldPath] = useState("");
  const [ruleKind, setRuleKind] = useState<RuleKindGql>("REQUIRED");
  const [ruleValueType, setRuleValueType] = useState<FieldValueTypeGql>("TEXT");
  const [ruleTargetCollectionId, setRuleTargetCollectionId] = useState("");

  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const liveCollectionsQuery = useQuery({
    queryKey: ["node-data-collections", node, false],
    queryFn: ({ signal }) =>
      appGraphQL<{ collections: CollectionObject[] }>(
        COLLECTIONS_QUERY,
        { node, includeDeleted: false },
        signal,
      ).then((data) => data.collections),
    retry: false,
  });

  const allCollectionsQuery = useQuery({
    queryKey: ["node-data-collections", node, true],
    queryFn: ({ signal }) =>
      appGraphQL<{ collections: CollectionObject[] }>(
        COLLECTIONS_QUERY,
        { node, includeDeleted: true },
        signal,
      ).then((data) => data.collections),
    enabled: canAdminister,
    retry: false,
  });

  const liveCollections = liveCollectionsQuery.data ?? [];
  const deletedCollections = (allCollectionsQuery.data ?? []).filter(
    (collection) => collection.deletedAt !== null,
  );
  const selectedCollection =
    liveCollections.find((item) => item.id === selectedCollectionId) ?? null;

  const recordsQuery = useQuery({
    queryKey: [
      "node-data-records",
      node,
      selectedCollection?.id ?? "",
      recordOffset,
      showDeletedRecords,
    ],
    queryFn: ({ signal }) =>
      appGraphQL<{ records: RecordPageObject }>(
        RECORDS_QUERY,
        {
          node,
          collectionId: selectedCollection!.id,
          limit: RECORD_PAGE_SIZE,
          offset: recordOffset,
          includeDeleted: showDeletedRecords,
        },
        signal,
      ).then((data) => data.records),
    enabled: selectedCollection !== null,
    retry: false,
  });

  const recordVersionsQuery = useQuery({
    queryKey: [
      "node-data-record-versions",
      node,
      selectedCollection?.id ?? "",
      selectedRecordId ?? "",
      historyOffset,
    ],
    queryFn: ({ signal }) =>
      appGraphQL<{ recordVersions: RecordVersionObject[] }>(
        RECORD_VERSIONS_QUERY,
        {
          node,
          collectionId: selectedCollection!.id,
          recordId: selectedRecordId!,
          limit: HISTORY_PAGE_SIZE,
          offset: historyOffset,
        },
        signal,
      ).then((data) => data.recordVersions),
    enabled:
      selectedCollection !== null &&
      selectedRecordId !== null &&
      detailTab === "history",
    retry: false,
  });

  const violationsQuery = useQuery({
    queryKey: ["node-data-violations", node, selectedCollection?.id ?? ""],
    queryFn: ({ signal }) =>
      appGraphQL<{ collectionRuleViolations: RuleViolationObject[] }>(
        COLLECTION_VIOLATIONS_QUERY,
        {
          node,
          collectionId: selectedCollection!.id,
        },
        signal,
      ).then((data) => data.collectionRuleViolations),
    enabled:
      canAdminister && selectedCollection !== null && detailTab === "rules",
    retry: false,
  });

  async function runAction(action: () => Promise<void>) {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      await action();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setBusy(false);
    }
  }

  function selectCollection(id: string) {
    setSelectedCollectionId(id);
    setDetailTab("records");
    setRecordOffset(0);
    setShowDeletedRecords(false);
    setSelectedRecordId(null);
    setHistoryOffset(0);
    setRuleFieldPath("");
    setRuleKind("REQUIRED");
    setRuleValueType("TEXT");
    setRuleTargetCollectionId(id);
    setError("");
  }

  function openRecordHistory(recordId: string) {
    setSelectedRecordId(recordId);
    setHistoryOffset(0);
    setDetailTab("history");
  }

  async function createCollection() {
    const name = newCollectionName.trim();
    if (!name) return;
    const rawRetention = newRetentionDays.trim();
    let retentionDays: number | null = null;
    if (rawRetention !== "") {
      if (!/^\d+$/.test(rawRetention) || Number(rawRetention) < 1) {
        setError(t("dataRetentionDaysInvalid"));
        return;
      }
      retentionDays = Number(rawRetention);
    }
    await runAction(async () => {
      const result = await appGraphQL<{ createCollection: CollectionObject }>(
        CREATE_COLLECTION_MUTATION,
        { node, name, retentionDays },
      );
      setNewCollectionName("");
      setNewRetentionDays("");
      selectCollection(result.createCollection.id);
      await client.invalidateQueries({
        queryKey: ["node-data-collections", node],
      });
    });
  }

  async function deleteCollection(collection: CollectionObject) {
    await runAction(async () => {
      await appGraphQL<{ deleteCollection: { id: string } }>(
        DELETE_COLLECTION_MUTATION,
        { node, id: collection.id },
      );
      if (selectedCollectionId === collection.id) {
        setSelectedCollectionId(null);
        setSelectedRecordId(null);
        setRecordOffset(0);
        setHistoryOffset(0);
      }
      await client.invalidateQueries({
        queryKey: ["node-data-collections", node],
      });
    });
  }

  async function restoreCollection(collection: CollectionObject) {
    await runAction(async () => {
      await appGraphQL<{ restoreCollection: { id: string } }>(
        RESTORE_COLLECTION_MUTATION,
        { node, id: collection.id },
      );
      await client.invalidateQueries({
        queryKey: ["node-data-collections", node],
      });
    });
  }

  async function addRule(collection: CollectionObject) {
    const fieldPath = ruleFieldPath.trim();
    if (!fieldPath) return;
    const resolvedTarget =
      ruleTargetCollectionId || liveCollections[0]?.id || "";
    if (ruleKind === "REFERENCE" && !resolvedTarget) return;
    await runAction(async () => {
      await appGraphQL<{ setCollectionRule: CollectionRuleObject }>(
        SET_COLLECTION_RULE_MUTATION,
        {
          node,
          collectionId: collection.id,
          fieldPath,
          ruleKind,
          valueType: ruleKind === "TYPE" ? ruleValueType : null,
          targetCollectionId: ruleKind === "REFERENCE" ? resolvedTarget : null,
        },
      );
      setRuleFieldPath("");
      await Promise.all([
        client.invalidateQueries({
          queryKey: ["node-data-collections", node],
        }),
        client.invalidateQueries({
          queryKey: ["node-data-violations", node, collection.id],
        }),
      ]);
    });
  }

  async function removeRule(collection: CollectionObject, ruleId: string) {
    await runAction(async () => {
      await appGraphQL<{ removeCollectionRule: boolean }>(
        REMOVE_COLLECTION_RULE_MUTATION,
        { node, collectionId: collection.id, ruleId },
      );
      await Promise.all([
        client.invalidateQueries({
          queryKey: ["node-data-collections", node],
        }),
        client.invalidateQueries({
          queryKey: ["node-data-violations", node, collection.id],
        }),
      ]);
    });
  }

  async function restoreRecord(collection: CollectionObject, recordId: string) {
    await runAction(async () => {
      await appGraphQL<{ restoreRecord: RecordWriteResultObject }>(
        RESTORE_RECORD_MUTATION,
        { node, collectionId: collection.id, id: recordId },
      );
      await Promise.all([
        client.invalidateQueries({
          queryKey: ["node-data-records", node, collection.id],
        }),
        client.invalidateQueries({
          queryKey: [
            "node-data-record-versions",
            node,
            collection.id,
            recordId,
          ],
        }),
      ]);
    });
  }

  const recordsPage = recordsQuery.data;
  const recordRows = recordsPage?.records ?? [];
  const totalRecords = recordsPage?.total ?? 0;
  const versions = recordVersionsQuery.data ?? [];
  const violations = violationsQuery.data ?? [];
  const activeTargetCollectionId =
    ruleTargetCollectionId &&
    liveCollections.some((item) => item.id === ruleTargetCollectionId)
      ? ruleTargetCollectionId
      : (liveCollections[0]?.id ?? "");

  return (
    <Panel title={t("dataTitle")}>
      <div className="grid min-w-0 gap-4" data-node-data={node}>
        <Hint>{t("dataHelp")}</Hint>
        {error && <Alert>{error}</Alert>}
        {busy && (
          <output className="text-xs text-muted-foreground">
            {t("dataBusy")}
          </output>
        )}

        <div className="grid min-w-0 gap-3">
          <h3 className="text-xs font-semibold text-foreground">
            {t("dataCollections")}
          </h3>

          {canAdminister && (
            <form
              className={inlineFormClass}
              onSubmit={(event) => {
                event.preventDefault();
                void createCollection();
              }}
            >
              <Field label={t("dataCollectionName")}>
                <Input
                  required
                  className="font-mono sm:w-52"
                  placeholder={t("dataCollectionNamePlaceholder")}
                  value={newCollectionName}
                  disabled={busy}
                  onChange={(event) => setNewCollectionName(event.target.value)}
                />
              </Field>
              <Field label={t("dataRetentionDays")}>
                <Input
                  type="number"
                  min={1}
                  step={1}
                  className="font-mono tabular sm:w-36"
                  value={newRetentionDays}
                  disabled={busy}
                  onChange={(event) => setNewRetentionDays(event.target.value)}
                />
              </Field>
              <Button
                type="submit"
                size="sm"
                disabled={busy || !newCollectionName.trim()}
              >
                {t("dataCreateCollection")}
              </Button>
            </form>
          )}

          {liveCollectionsQuery.isPending && <Loading />}
          {liveCollectionsQuery.isError && (
            <Alert retry={() => void liveCollectionsQuery.refetch()}>
              {liveCollectionsQuery.error.message}
            </Alert>
          )}
          {!liveCollectionsQuery.isPending &&
            !liveCollectionsQuery.isError &&
            liveCollections.length === 0 && (
              <p className="text-xs text-muted-foreground">
                {t("dataCollectionsEmpty")}
              </p>
            )}
          {liveCollections.length > 0 && (
            <RowList>
              {liveCollections.map((collection) => {
                const isSelected = collection.id === selectedCollection?.id;
                return (
                  <div
                    key={collection.id}
                    data-collection={collection.name}
                    className="grid min-w-0 grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-2 py-2"
                  >
                    <div className="grid min-w-0 gap-0.5">
                      <span className="flex min-w-0 flex-wrap items-center gap-2">
                        <span className="truncate font-mono font-medium text-foreground">
                          {collection.name}
                        </span>
                        <span className="text-[11px] text-muted-foreground">
                          {interpolate(t("dataRulesCount"), {
                            count: collection.rules.length,
                          })}
                        </span>
                        {collection.retentionDays !== null && (
                          <span className="font-mono text-[11px] text-faint tabular">
                            {collection.retentionDays}{" "}
                            {t("dataRetentionDaysHelp")}
                          </span>
                        )}
                      </span>
                      <span className="truncate font-mono text-[11px] text-faint">
                        {collection.id}
                      </span>
                    </div>
                    <div className="flex flex-wrap gap-1.5">
                      <Button
                        type="button"
                        size="sm"
                        variant={isSelected ? "secondary" : "outline"}
                        aria-pressed={isSelected}
                        onClick={() => selectCollection(collection.id)}
                      >
                        {t(
                          isSelected
                            ? "dataSelectedCollection"
                            : "dataSelectCollection",
                        )}
                      </Button>
                      {canAdminister && (
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          disabled={busy}
                          onClick={() => void deleteCollection(collection)}
                        >
                          {t("dataDeleteCollection")}
                        </Button>
                      )}
                    </div>
                  </div>
                );
              })}
            </RowList>
          )}

          {canAdminister && (
            <Disclosure
              summary={`${t("dataDeletedCollections")} (${deletedCollections.length})`}
              data-deleted-collections
            >
              <Hint>{t("dataDeletedCollectionsNote")}</Hint>
              {allCollectionsQuery.isPending && <Loading />}
              {allCollectionsQuery.isError && (
                <Alert retry={() => void allCollectionsQuery.refetch()}>
                  {allCollectionsQuery.error.message}
                </Alert>
              )}
              {deletedCollections.map((collection) => (
                <div
                  key={collection.id}
                  data-deleted-collection={collection.name}
                  className="flex min-w-0 flex-wrap items-center justify-between gap-2 border-b border-border py-2 last:border-b-0"
                >
                  <div className="grid min-w-0 gap-0.5">
                    <span className="flex items-center gap-2">
                      <span className="truncate font-mono text-xs text-foreground">
                        {collection.name}
                      </span>
                      <StateBadge tone="warning">
                        {t("dataDeletedBadge")}
                      </StateBadge>
                    </span>
                    {collection.purgeAfter && (
                      <span className="font-mono text-[11px] text-faint">
                        {t("dataPurgeAfter")}:{" "}
                        {formatTimestamp(collection.purgeAfter, locale)}
                      </span>
                    )}
                  </div>
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    disabled={busy}
                    onClick={() => void restoreCollection(collection)}
                  >
                    {t("dataRestoreCollection")}
                  </Button>
                </div>
              ))}
            </Disclosure>
          )}
        </div>

        {!selectedCollection && liveCollections.length > 0 && (
          <Hint>{t("dataSelectCollectionHint")}</Hint>
        )}

        {selectedCollection && (
          <div
            className="grid min-w-0 gap-3 border-t border-border pt-4"
            data-selected-collection={selectedCollection.name}
          >
            <div className="flex flex-wrap items-baseline gap-2">
              <h3 className="font-mono text-[13px] font-semibold text-foreground">
                {selectedCollection.name}
              </h3>
              <span className="font-mono text-[11px] text-faint">
                {selectedCollection.id}
              </span>
            </div>

            <Tabs
              value={detailTab}
              onValueChange={(value) => setDetailTab(value as DetailTab)}
              className="grid min-w-0 gap-3"
            >
              <TabsList className="px-0">
                <TabsTrigger value="records">{t("dataTabRecords")}</TabsTrigger>
                <TabsTrigger value="history">{t("dataTabHistory")}</TabsTrigger>
                <TabsTrigger value="rules">{t("dataTabRules")}</TabsTrigger>
              </TabsList>

              <TabsContent value="records" className="grid min-w-0 gap-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <Check
                    checked={showDeletedRecords}
                    onChange={(event) => {
                      setShowDeletedRecords(event.target.checked);
                      setRecordOffset(0);
                    }}
                  >
                    {t("dataShowDeletedRecords")}
                  </Check>
                  {recordsPage && (
                    <span className="font-mono text-[11px] text-muted-foreground tabular">
                      {interpolate(t("dataRecordsTotal"), {
                        count: totalRecords,
                      })}
                    </span>
                  )}
                </div>
                {showDeletedRecords && (
                  <Hint>{t("dataRecordDeletedWindow")}</Hint>
                )}

                {recordsQuery.isPending && <Loading />}
                {recordsQuery.isError && (
                  <Alert retry={() => void recordsQuery.refetch()}>
                    {recordsQuery.error.message}
                  </Alert>
                )}
                {!recordsQuery.isPending &&
                  !recordsQuery.isError &&
                  recordRows.length === 0 && (
                    <p className="text-xs text-muted-foreground">
                      {t("dataRecordsEmpty")}
                    </p>
                  )}
                {recordRows.length > 0 && (
                  <div className="grid min-w-0 gap-3">
                    {recordRows.map((record) => {
                      const isDeleted = record.deletedAt !== null;
                      return (
                        <div
                          key={record.id}
                          data-record={record.id}
                          className="grid min-w-0 gap-2 rounded-md border border-border p-3"
                        >
                          <div className="flex flex-wrap items-center justify-between gap-2">
                            <div className="flex min-w-0 flex-wrap items-center gap-2">
                              <Button
                                type="button"
                                variant="link"
                                size="sm"
                                className="h-auto p-0 font-mono text-xs"
                                onClick={() => openRecordHistory(record.id)}
                              >
                                {record.id}
                              </Button>
                              <StateBadge
                                tone={isDeleted ? "warning" : "neutral"}
                              >
                                {interpolate(t("dataRecordVersion"), {
                                  version: record.version,
                                })}
                              </StateBadge>
                              {isDeleted && (
                                <StateBadge tone="danger">
                                  {t("dataDeletedBadge")}
                                </StateBadge>
                              )}
                            </div>
                            <div className="flex flex-wrap gap-1.5">
                              <Button
                                type="button"
                                variant="outline"
                                size="sm"
                                onClick={() => openRecordHistory(record.id)}
                              >
                                {t("dataViewHistory")}
                              </Button>
                              {isDeleted && canAdminister && (
                                <Button
                                  type="button"
                                  variant="outline"
                                  size="sm"
                                  disabled={busy}
                                  onClick={() =>
                                    void restoreRecord(
                                      selectedCollection,
                                      record.id,
                                    )
                                  }
                                >
                                  {t("dataRecordRestore")}
                                </Button>
                              )}
                            </div>
                          </div>
                          <div className="flex flex-wrap gap-x-4 gap-y-1 text-[11px] text-muted-foreground">
                            <span>
                              {t("dataRecordUpdatedBy")}:{" "}
                              <span className="font-mono">
                                {record.updatedBy}
                              </span>
                            </span>
                            <span>
                              {t("dataRecordUpdatedAt")}:{" "}
                              <span className="font-mono">
                                {formatTimestamp(record.updatedAt, locale)}
                              </span>
                            </span>
                            {isDeleted && record.purgeAfter && (
                              <span>
                                {t("dataPurgeAfter")}:{" "}
                                <span className="font-mono">
                                  {formatTimestamp(record.purgeAfter, locale)}
                                </span>
                              </span>
                            )}
                          </div>
                          <JsonView value={record.data} />
                        </div>
                      );
                    })}
                  </div>
                )}

                <Pager
                  page={Math.floor(recordOffset / RECORD_PAGE_SIZE) + 1}
                  previous={{
                    disabled: recordOffset === 0 || recordsQuery.isFetching,
                    go: () =>
                      setRecordOffset(
                        Math.max(0, recordOffset - RECORD_PAGE_SIZE),
                      ),
                  }}
                  next={{
                    disabled:
                      !recordsPage ||
                      recordOffset + RECORD_PAGE_SIZE >= totalRecords ||
                      recordsQuery.isFetching,
                    go: () => setRecordOffset(recordOffset + RECORD_PAGE_SIZE),
                  }}
                />
              </TabsContent>

              <TabsContent value="history" className="grid min-w-0 gap-3">
                {!selectedRecordId && (
                  <Hint>{t("dataHistorySelectRecord")}</Hint>
                )}
                {selectedRecordId && (
                  <>
                    <div className="flex flex-wrap items-center gap-2 text-xs">
                      <span className="text-muted-foreground">
                        {t("dataHistoryRecordLabel")}:
                      </span>
                      <span className="font-mono text-foreground">
                        {selectedRecordId}
                      </span>
                    </div>
                    {recordVersionsQuery.isPending && <Loading />}
                    {recordVersionsQuery.isError && (
                      <Alert retry={() => void recordVersionsQuery.refetch()}>
                        {recordVersionsQuery.error.message}
                      </Alert>
                    )}
                    {!recordVersionsQuery.isPending &&
                      !recordVersionsQuery.isError &&
                      versions.length === 0 && (
                        <p className="text-xs text-muted-foreground">
                          {t("dataHistoryEmpty")}
                        </p>
                      )}
                    {versions.map((entry) => {
                      const facts: Array<readonly [string, string, boolean?]> =
                        [
                          [
                            t("dataProvenanceChangedBy"),
                            entry.provenance.changedBy,
                            true,
                          ],
                          [
                            t("dataProvenanceChangedAt"),
                            formatTimestamp(entry.provenance.changedAt, locale),
                            true,
                          ],
                          [
                            t("dataChangedFields"),
                            entry.changedFields.length > 0
                              ? entry.changedFields.join(", ")
                              : t("dataNoChangedFields"),
                            true,
                          ],
                        ];
                      if (entry.provenance.runId) {
                        facts.push([
                          t("dataProvenanceRunId"),
                          entry.provenance.runId,
                          true,
                        ]);
                      }
                      if (entry.provenance.appVersionId) {
                        facts.push([
                          t("dataProvenanceAppVersionId"),
                          entry.provenance.appVersionId,
                          true,
                        ]);
                      }
                      if (entry.provenance.scriptToolVersion) {
                        facts.push([
                          t("dataProvenanceScriptToolVersion"),
                          entry.provenance.scriptToolVersion,
                          true,
                        ]);
                      }
                      if (entry.provenance.causeEventId) {
                        facts.push([
                          t("dataProvenanceCauseEventId"),
                          entry.provenance.causeEventId,
                          true,
                        ]);
                      }
                      return (
                        <div
                          key={entry.id}
                          data-record-version={entry.version}
                          className="grid min-w-0 gap-3 rounded-md border border-border p-3"
                        >
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="font-mono text-xs font-medium text-foreground tabular">
                              {interpolate(t("dataRecordVersion"), {
                                version: entry.version,
                              })}
                            </span>
                            <StateBadge
                              tone={CHANGE_KIND_TONES[entry.changeKind]}
                            >
                              {t(`dataChangeKind_${entry.changeKind}`)}
                            </StateBadge>
                          </div>
                          <Facts items={facts} />
                          <div className="grid min-w-0 gap-1">
                            <span className="text-[11px] font-medium text-muted-foreground">
                              {t("dataEvidence")}
                            </span>
                            <JsonView value={entry.evidence} />
                          </div>
                          <div className="grid min-w-0 gap-1">
                            <span className="text-[11px] font-medium text-muted-foreground">
                              {t("dataSnapshot")}
                            </span>
                            <JsonView value={entry.data} />
                          </div>
                        </div>
                      );
                    })}
                    <Pager
                      page={Math.floor(historyOffset / HISTORY_PAGE_SIZE) + 1}
                      previous={{
                        disabled:
                          historyOffset === 0 || recordVersionsQuery.isFetching,
                        go: () =>
                          setHistoryOffset(
                            Math.max(0, historyOffset - HISTORY_PAGE_SIZE),
                          ),
                      }}
                      next={{
                        disabled:
                          versions.length < HISTORY_PAGE_SIZE ||
                          recordVersionsQuery.isFetching,
                        go: () =>
                          setHistoryOffset(historyOffset + HISTORY_PAGE_SIZE),
                      }}
                    />
                  </>
                )}
              </TabsContent>

              <TabsContent value="rules" className="grid min-w-0 gap-4">
                <div className="grid min-w-0 gap-2">
                  <h4 className="text-xs font-semibold text-foreground">
                    {t("dataRules")}
                  </h4>
                  {selectedCollection.rules.length === 0 ? (
                    <p className="text-xs text-muted-foreground">
                      {t("dataRulesEmpty")}
                    </p>
                  ) : (
                    <RowList>
                      {selectedCollection.rules.map((rule) => (
                        <div
                          key={rule.id}
                          data-rule={rule.id}
                          className="flex min-w-0 flex-wrap items-center justify-between gap-2 py-2"
                        >
                          <div className="flex min-w-0 flex-wrap items-center gap-2 text-xs">
                            <span className="font-mono font-medium text-foreground">
                              {rule.fieldPath}
                            </span>
                            <StateBadge tone="neutral">
                              {t(`dataRuleKind_${rule.kind}`)}
                            </StateBadge>
                            {rule.kind === "TYPE" && rule.valueType && (
                              <span className="font-mono text-muted-foreground">
                                {t(`dataValueType_${rule.valueType}`)}
                              </span>
                            )}
                            {rule.kind === "REFERENCE" &&
                              rule.targetCollectionName && (
                                <span className="font-mono text-muted-foreground">
                                  {t("dataRuleTargetPrefix")}{" "}
                                  {rule.targetCollectionName}
                                </span>
                              )}
                          </div>
                          {canAdminister && (
                            <Button
                              type="button"
                              size="sm"
                              variant="ghost"
                              disabled={busy}
                              onClick={() =>
                                void removeRule(selectedCollection, rule.id)
                              }
                            >
                              {t("dataRuleRemove")}
                            </Button>
                          )}
                        </div>
                      ))}
                    </RowList>
                  )}
                </div>

                {canAdminister && (
                  <>
                    <form
                      className={inlineFormClass}
                      onSubmit={(event) => {
                        event.preventDefault();
                        void addRule(selectedCollection);
                      }}
                    >
                      <Field label={t("dataRuleFieldPath")}>
                        <Input
                          required
                          className="font-mono sm:w-48"
                          placeholder={t("dataRuleFieldPathPlaceholder")}
                          value={ruleFieldPath}
                          disabled={busy}
                          onChange={(event) =>
                            setRuleFieldPath(event.target.value)
                          }
                        />
                      </Field>
                      <Field label={t("dataRuleKind")}>
                        <NativeSelect
                          wrapperClassName="sm:w-44"
                          value={ruleKind}
                          disabled={busy}
                          onChange={(event) =>
                            setRuleKind(event.target.value as RuleKindGql)
                          }
                        >
                          {RULE_KINDS.map((kind) => (
                            <option key={kind} value={kind}>
                              {t(`dataRuleKind_${kind}`)}
                            </option>
                          ))}
                        </NativeSelect>
                      </Field>
                      {ruleKind === "TYPE" && (
                        <Field label={t("dataRuleValueType")}>
                          <NativeSelect
                            wrapperClassName="sm:w-44"
                            value={ruleValueType}
                            disabled={busy}
                            onChange={(event) =>
                              setRuleValueType(
                                event.target.value as FieldValueTypeGql,
                              )
                            }
                          >
                            {VALUE_TYPES.map((valueType) => (
                              <option key={valueType} value={valueType}>
                                {t(`dataValueType_${valueType}`)}
                              </option>
                            ))}
                          </NativeSelect>
                        </Field>
                      )}
                      {ruleKind === "REFERENCE" && (
                        <Field label={t("dataRuleTargetCollection")}>
                          <NativeSelect
                            wrapperClassName="sm:w-48"
                            value={activeTargetCollectionId}
                            disabled={busy || liveCollections.length === 0}
                            onChange={(event) =>
                              setRuleTargetCollectionId(event.target.value)
                            }
                          >
                            {liveCollections.map((item) => (
                              <option key={item.id} value={item.id}>
                                {item.name}
                              </option>
                            ))}
                          </NativeSelect>
                        </Field>
                      )}
                      <Button
                        type="submit"
                        size="sm"
                        disabled={
                          busy ||
                          !ruleFieldPath.trim() ||
                          (ruleKind === "REFERENCE" &&
                            !activeTargetCollectionId)
                        }
                      >
                        {t("dataRuleAdd")}
                      </Button>
                    </form>

                    <div
                      className="grid min-w-0 gap-2 border-t border-border pt-4"
                      data-rule-violations
                    >
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <h4 className="text-xs font-semibold text-foreground">
                          {t("dataViolations")}
                        </h4>
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          disabled={violationsQuery.isFetching}
                          onClick={() => void violationsQuery.refetch()}
                        >
                          {t("dataViolationsRefresh")}
                        </Button>
                      </div>
                      {violationsQuery.isPending && <Loading />}
                      {violationsQuery.isError && (
                        <Alert retry={() => void violationsQuery.refetch()}>
                          {violationsQuery.error.message}
                        </Alert>
                      )}
                      {!violationsQuery.isPending &&
                        !violationsQuery.isError &&
                        violations.length === 0 && (
                          <p className="text-xs text-muted-foreground">
                            {t("dataViolationsEmpty")}
                          </p>
                        )}
                      {violations.length > 0 && (
                        <RowList>
                          {violations.map((violation, index) => (
                            <div
                              key={`${violation.recordId}:${violation.ruleId}:${index}`}
                              data-violation={`${violation.recordId}:${violation.fieldPath}`}
                              className="grid min-w-0 gap-1 py-2 text-xs"
                            >
                              <div className="flex flex-wrap items-center gap-2">
                                <span className="text-muted-foreground">
                                  {t("dataViolationRecord")}:{" "}
                                  <span className="font-mono text-foreground">
                                    {violation.recordId}
                                  </span>
                                </span>
                                <span className="font-mono text-foreground">
                                  {violation.fieldPath}
                                </span>
                                <StateBadge tone="danger">
                                  {violation.ruleKind}
                                </StateBadge>
                              </div>
                              <p className="text-muted-foreground">
                                {violation.message}
                              </p>
                            </div>
                          ))}
                        </RowList>
                      )}
                    </div>
                  </>
                )}
              </TabsContent>
            </Tabs>
          </div>
        )}
      </div>
    </Panel>
  );
}
