import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import { api } from "../api/client";
import { queries } from "../api/queries";
import { CreditsField } from "../components/credits-field";
import { FormFooter, onSubmit } from "../components/form";
import {
  Disclosure,
  formClass,
  Group,
  Notice,
  pairClass,
} from "../components/patterns";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { FilePicker } from "../files/file-picker";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { usableModels } from "../workspaces/model";
import {
  DEFAULT_JUDGMENT_ATTEMPTS,
  DEFAULT_PARTICIPANTS,
  MAX_JUDGMENT_ATTEMPTS,
  MAX_PARTICIPANTS,
  newTask,
  TITLE_MAX,
} from "./model";

const text = localized(
  {
    title: "New Task",
    request: "What should be done?",
    requestHint:
      "This text becomes revision 1 of the Goal, and work starts at once. Say how you will know that it is done.",
    files: "Input files",
    participants: "Agents at the start",
    participantsHint:
      "They share this Task and decide among themselves who does what. More can join later.",
    limit: "Spending limit in credits",
    limitHint: "Optional. Part of it is kept back for judging the Goal.",
    more: "More settings",
    name: "Title",
    nameHint: "Optional. Left empty, it comes from your request.",
    attempts: "Goal judgments at most",
    attemptsHint: "After that many the Task waits for a person.",
    start: "Start Task",
    noModelShared:
      "No model can run here yet. A Shared Workspace never uses a Member's own ChatGPT Plan, so its Owner has to add a Connection and a model.",
    noModelPersonal:
      "No model can run here yet. Connect your ChatGPT Plan or add a Connection and a model.",
    toConnections: "Open Connections and models",
    noAgent:
      "No Agent is saved here yet, and a Task needs at least one to work on it.",
    toAgents: "Open Agents and Skills",
  },
  {
    title: "新しいタスク",
    request: "何をしてほしいですか？",
    requestHint:
      "この文章がゴールの第 1 版になり、すぐに作業が始まります。何をもって完了とするかも書いてください。",
    files: "入力ファイル",
    participants: "最初に参加するエージェントの数",
    participantsHint:
      "このタスクを共有し、誰が何をするかはエージェント同士で決めます。あとから増えることもあります。",
    limit: "費用の上限（クレジット）",
    limitHint: "省略できます。一部はゴール判定用に確保されます。",
    more: "詳細設定",
    name: "タイトル",
    nameHint: "省略すると、依頼内容から付けます。",
    attempts: "ゴール判定の最大回数",
    attemptsHint: "この回数に達すると、人の判断を待ちます。",
    start: "タスクを開始",
    noModelShared:
      "このワークスペースで使えるモデルがまだありません。共有ワークスペースがメンバー個人の ChatGPT Plan を使うことはないため、オーナーが接続とモデルを追加する必要があります。",
    noModelPersonal:
      "このワークスペースで使えるモデルがまだありません。ChatGPT Plan を接続するか、接続とモデルを追加してください。",
    toConnections: "接続とモデルを開く",
    noAgent:
      "このワークスペースにはエージェントがまだありません。タスクを始めるには 1 つ以上必要です。",
    toAgents: "エージェントとスキルを開く",
  },
);

type TaskDraft = { request: string; files: string[] };
export const emptyDraft: TaskDraft = { request: "", files: [] };

/** What has to exist before any Task can start here. */
function MissingSetup() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const models = useQuery(queries.models(workspace.id)).data;
  const agents = useQuery(queries.agents(workspace.id)).data;
  if (!models) return null;
  // An Agent runs on a model, so the model comes first.
  const noModel = usableModels(workspace, models).length === 0;
  if (!noModel && agents?.length !== 0) return null;
  const noModelHere =
    workspace.kind === "shared" ? copy.noModelShared : copy.noModelPersonal;
  return (
    <Notice tone="warning">
      {noModel ? noModelHere : copy.noAgent}{" "}
      <Link
        to={noModel ? "/w/$ws/connections" : "/w/$ws/agents"}
        params={{ ws: workspace.id }}
        className="underline underline-offset-2"
      >
        {noModel ? copy.toConnections : copy.toAgents}
      </Link>
    </Notice>
  );
}

/** The request that becomes the Goal, with what limits the work on it. */
export function NewTaskDialog({
  draft,
  setDraft,
  close,
}: {
  /** Kept by the page, so closing the dialog by accident loses no text. */
  draft: TaskDraft;
  setDraft: (change: (draft: TaskDraft) => TaskDraft) => void;
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const navigate = useNavigate();
  const { workspace } = useWorkspace();
  const create = useMutation({
    mutationFn: (form: FormData) =>
      api.tasks.create(workspace.id, newTask(form, draft.files)),
    onSuccess: async (task) => {
      void client.invalidateQueries(queries.tasks(workspace.id));
      await navigate({
        to: "/w/$ws/tasks/$task",
        params: { ws: workspace.id, task: task.id },
      });
    },
  });
  return (
    <Modal title={copy.title} close={close} wide>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => create.mutate(form))}
      >
        <MissingSetup />
        <Field label={copy.request} hint={copy.requestHint}>
          <Textarea
            name="request"
            required
            rows={8}
            value={draft.request}
            onChange={(event) =>
              setDraft((known) => ({ ...known, request: event.target.value }))
            }
          />
        </Field>
        <Group legend={copy.files}>
          <FilePicker
            chosen={draft.files}
            choose={(change) =>
              setDraft((known) => ({ ...known, files: change(known.files) }))
            }
          />
        </Group>
        <div className={pairClass}>
          <Field label={copy.participants} hint={copy.participantsHint}>
            <Input
              name="participants"
              type="number"
              required
              min={1}
              max={MAX_PARTICIPANTS}
              defaultValue={DEFAULT_PARTICIPANTS}
            />
          </Field>
          <CreditsField name="limit" label={copy.limit} hint={copy.limitHint} />
        </div>
        <Disclosure summary={copy.more}>
          <div className={pairClass}>
            <Field label={copy.name} hint={copy.nameHint}>
              <Input name="title" maxLength={TITLE_MAX} autoComplete="off" />
            </Field>
            <Field label={copy.attempts} hint={copy.attemptsHint}>
              <Input
                name="judgment_attempts"
                type="number"
                required
                min={1}
                max={MAX_JUDGMENT_ATTEMPTS}
                defaultValue={DEFAULT_JUDGMENT_ATTEMPTS}
              />
            </Field>
          </div>
        </Disclosure>
        <FormFooter
          label={copy.start}
          pending={create.isPending}
          disabled={!draft.request.trim()}
          error={create.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
