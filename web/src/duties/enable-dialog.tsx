import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Duty } from "../api/types";
import { CopyField } from "../components/copy-field";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Hint, Notice, Pre, Section } from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatCredits } from "../format";
import { localized, Modal, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { dutyWords } from "./copy";
import { DutyFacts } from "./duty-facts";

const text = localized(
  {
    title: (duty: string) => `Enable "${duty}"`,
    help: "Review this configuration carefully. Once active, every trigger launches an ordinary Task under your authority.",
    budget: "Workspace monthly Budget",
    noBudget: "No Workspace cap (governed by Tenant Budget)",
    changed:
      "This Duty was modified while you were reviewing it. Load the latest version before enabling.",
    readAgain: "Load latest version",
    enable: "Enable Duty",
    sender: "Configure webhook sender",
    senderHelp:
      "Duty enabled. Sign each request body with HMAC-SHA256 (hex) using this secret and send it in the header X-Hub-Signature-256: sha256=<signature>.",
    body: "Request payload format",
    bodyHelp:
      "Provide a unique external_event_key per event so retries are safely deduplicated. The payload object is passed to the Task.",
    secret: "Webhook signing secret",
    once: "Displayed once only. Stopping and re-enabling this Duty generates a new secret and invalidates this one.",
    done: "Done",
  },
  {
    title: (duty) => `「${duty}」を有効化`,
    help: "無人実行を開始する前に設定を確認してください。トリガー発生のたびに、あなたを依頼者とするタスクが起動します。",
    budget: "ワークスペース月間予算",
    noBudget: "個別上限なし（テナント予算のみ適用）",
    changed:
      "確認中にデューティの定義が更新されました。最新の内容を読み込んでから有効化してください。",
    readAgain: "最新の内容を読み込む",
    enable: "有効化する",
    sender: "Webhook 送信元の設定",
    senderHelp:
      "デューティを有効化しました。送信元サービスでリクエストボディをこのシークレットで署名し（HMAC-SHA256 / hex）、X-Hub-Signature-256: sha256=<signature> ヘッダーを付与してください。",
    body: "リクエストボディ形式",
    bodyHelp:
      "イベントごとに固有の external_event_key を指定すると、再送時にも重複起動を防げます。payload がタスクに渡されます。",
    secret: "署名シークレット",
    once: "このシークレットは今回限り表示されます。再有効化すると新しいシークレットが発行されます。",
    done: "完了",
  },
);

/** The server refuses a body with any other field. */
const EVENT_BODY = '{"external_event_key": "event-1", "payload": {}}';

/**
 * The Requester reads what a Duty does before it runs unattended. They enable
 * what they read: a draft that moved on meanwhile has to be read again.
 */
export function EnableDialog({
  duty,
  close,
}: {
  duty: Duty;
  close: () => void;
}) {
  const copy = useCopy(text);
  const words = useCopy(dutyWords);
  const { locale } = useI18n();
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const budget = workspace.monthly_budget_nanocredits;
  const duties = queries.duties(workspace.id);
  const current = useQuery(duties).data?.find(({ id }) => id === duty.id);
  const [read, setRead] = useState(duty.definition);
  const changed =
    current && JSON.stringify(current.definition) !== JSON.stringify(read);
  const enable = useMutation({
    mutationFn: () => api.duties.enable(workspace.id, duty.id, read),
    onSuccess: ({ webhook_secret }) => {
      void client.invalidateQueries(duties);
      // Nothing returns the secret again, so it waits for no other answer.
      if (!webhook_secret) close();
    },
    // A refusal may mean that the Duty moved on, which the new list tells.
    onError: () => client.invalidateQueries(duties),
  });
  if (enable.data?.webhook_secret)
    return (
      <Modal title={copy.sender} close={close}>
        <Hint>{copy.senderHelp}</Hint>
        {enable.data.webhook_url && (
          <CopyField label={words.webhookUrl} value={enable.data.webhook_url} />
        )}
        <CopyField label={copy.body} value={EVENT_BODY} />
        <Hint>{copy.bodyHelp}</Hint>
        <CopyField label={copy.secret} value={enable.data.webhook_secret} />
        <Notice tone="warning">{copy.once}</Notice>
        <Button type="button" className="justify-self-end" onClick={close}>
          {copy.done}
        </Button>
      </Modal>
    );
  return (
    <Modal title={copy.title(read.title)} close={close} wide>
      <form className={formClass} onSubmit={onSubmit(() => enable.mutate())}>
        <Hint>{copy.help}</Hint>
        <Section title={words.goal} level={3}>
          <Pre>{read.goal}</Pre>
        </Section>
        <DutyFacts
          definition={read}
          also={[
            [
              copy.budget,
              budget === null
                ? copy.noBudget
                : words.credits(formatCredits(budget, locale)),
            ],
          ]}
        />
        {changed ? (
          <Notice role="status" tone="warning">
            <p>{copy.changed}</p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="mt-2"
              onClick={() => {
                setRead(current.definition);
                enable.reset();
              }}
            >
              {copy.readAgain}
            </Button>
          </Notice>
        ) : (
          <FormFooter
            label={copy.enable}
            pending={enable.isPending}
            error={enable.error}
            cancel={close}
          />
        )}
      </form>
    </Modal>
  );
}
