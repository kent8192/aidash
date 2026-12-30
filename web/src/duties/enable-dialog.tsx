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
    title: (duty: string) => `Enable “${duty}”`,
    help: "Check what it does before it runs without you. Each time it acts it starts an ordinary Task in your name.",
    budget: "Monthly Budget of the Workspace",
    noBudget: "None of its own; only the Tenant Budget limits a month.",
    changed:
      "This Duty changed while you were reading. What you read can no longer be enabled.",
    readAgain: "Read the new version",
    enable: "Enable",
    sender: "Set up the sender",
    senderHelp:
      "The Duty is enabled. The service that sends its events has to sign the body of each request with this secret (HMAC-SHA256, in hex) and send the header X-Hub-Signature-256: sha256=<signature>.",
    body: "Body of each request",
    bodyHelp:
      "Give every event its own key. Sending the same key again starts nothing new, so a delivery can be repeated safely. The payload is what the Task gets to read.",
    secret: "Signing secret",
    once: "The secret is shown only here. Enabling the Duty again makes a new one.",
    done: "Done",
  },
  {
    title: (duty) => `「${duty}」を有効にする`,
    help: "あなたがいない間も動きます。内容を確かめてください。動くたびに、あなたを依頼者とする通常のタスクが始まります。",
    budget: "ワークスペースの月間予算",
    noBudget: "個別の上限なし（1 か月の上限はテナントの予算だけです）",
    changed:
      "読んでいる間に職務の内容が変わりました。先ほどの内容では有効にできません。",
    readAgain: "新しい内容を読む",
    enable: "有効にする",
    sender: "送信側を設定する",
    senderHelp:
      "職務は有効になりました。イベントを送るサービスでは、リクエストの本文にこの秘密の値で署名し（HMAC-SHA256、16 進数）、X-Hub-Signature-256: sha256=<署名> ヘッダーを付けて送ります。",
    body: "リクエストの本文",
    bodyHelp:
      "イベントごとに別のキーを付けてください。同じキーを送り直しても新しいタスクは始まらないため、再送しても問題ありません。payload の内容はタスクに渡されます。",
    secret: "署名用の秘密の値",
    once: "秘密の値は、この画面でしか表示しません。職務を有効にし直すと、新しい値が発行されます。",
    done: "閉じる",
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
