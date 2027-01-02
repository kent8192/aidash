import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { toast } from "sonner";
import { api } from "../api/client";
import { refreshRegistry } from "../api/queries";
import type { Plugin } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { Check, formClass, Hint, Notice } from "../components/patterns";
import { useTenant } from "../tenants/context";
import { localized, Modal, useCopy } from "../ui";
import { mayEnable, verdictOf } from "./model";
import { CheckReport } from "./report";

const text = localized(
  {
    title: (name: string) => `Save & enable ${name}`,
    help: "Agents in this Tenant configured with this Plugin will be able to load this pinned snapshot across all Workspaces. Passing tests, Goal judgments, or Marketplace listings never enable a Plugin automatically.",
    untested: "This snapshot has not been tested yet.",
    failed: "The most recent isolated test failed:",
    anyway: "I understand the risks and want to enable this Plugin anyway",
    keep: "Persist Plugin data across Runs",
    keepHelp:
      "When disabled, each Run starts clean. When enabled, each Workspace + Agent pair keeps one versioned state snapshot with optimistic conflict protection.",
    enable: "Save & enable",
    done: "Plugin enabled.",
  },
  {
    title: (name) => `${name} を保存して有効化`,
    help: "このプラグインを紐づけたエージェントが、テナント内の全ワークスペースでこの固定版を利用できるようになります。テスト合格やゴール判定、Marketplace 掲載によって自動有効化されることはありません。",
    untested: "このスナップショットはまだテストされていません。",
    failed: "直近の隔離テストは不合格でした:",
    anyway: "リスクを理解したうえで有効化する",
    keep: "Run 間でプラグインデータを永続化する",
    keepHelp:
      "オフの場合は毎回空の状態から開始します。オンにするとワークスペースとエージェントごとにバージョン付きで状態を保持し、競合時は上書きを防ぎます。",
    enable: "保存して有効化",
    done: "プラグインを有効化しました。",
  },
);

/** The one way a Plugin becomes usable: a person decides to keep this copy. */
export const EnableDialog = ({
  plugin,
  close,
}: {
  plugin: Plugin;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const [keeps_data, setKeepsData] = useState(plugin.keeps_data);
  const verdict = verdictOf(plugin);
  const [acknowledged, setAcknowledged] = useState(false);
  const enable = useMutation({
    mutationFn: () => api.plugins.enable(tenant.id, plugin.id, { keeps_data }),
    onSuccess: async () => {
      toast.success(copy.done);
      close();
      await refreshRegistry(client, tenant.id, "plugins");
    },
  });
  return (
    <Modal title={copy.title(plugin.package.name)} close={close}>
      <form className={formClass} onSubmit={onSubmit(() => enable.mutate())}>
        <Hint>{copy.help}</Hint>
        {verdict !== "passed" && (
          <Notice tone="warning">
            <div className="grid gap-2.5">
              <p>{verdict === "untested" ? copy.untested : copy.failed}</p>
              {plugin.last_check && (
                <div className="text-foreground">
                  <CheckReport check={plugin.last_check} />
                </div>
              )}
              <Check
                checked={acknowledged}
                onChange={(event) => setAcknowledged(event.target.checked)}
              >
                {copy.anyway}
              </Check>
            </div>
          </Notice>
        )}
        <div className="grid gap-1.5">
          <Check
            checked={keeps_data}
            onChange={(event) => setKeepsData(event.target.checked)}
          >
            {copy.keep}
          </Check>
          <Hint className="pl-[22px]">{copy.keepHelp}</Hint>
        </div>
        <FormFooter
          label={copy.enable}
          pending={enable.isPending}
          disabled={!mayEnable(plugin, acknowledged)}
          error={enable.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
