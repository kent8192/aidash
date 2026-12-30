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
    title: (name: string) => `Save and enable ${name}`,
    help: "Agents of this Tenant that name this Plugin can use this exact copy from now on, in every Workspace. Only you enable it: a passing test, a met Goal or a Marketplace entry never does.",
    untested: "Nobody has tested this copy yet.",
    failed: "The last test did not pass:",
    anyway: "I know this and want to enable it anyway",
    keep: "Keep its data between Runs",
    keepHelp:
      "Off, each Run starts empty. On, every Agent has one saved version in each Workspace. When two Runs started from the same version, the later save is refused and that Run is told; it never overwrites the first.",
    enable: "Save and enable",
    done: "The Plugin is enabled.",
  },
  {
    title: (name) => `${name} を保存して有効にする`,
    help: "このプラグインを使うように設定されたエージェントが、テナントのどのワークスペースでもこの固定版を使えるようになります。有効にできるのは人だけです。検査の合格、ゴールの達成、マーケットプレイスへの掲載で自動的に有効になることはありません。",
    untested: "この版はまだ検査されていません。",
    failed: "最後の検査は不合格でした。",
    anyway: "内容を理解したうえで、それでも有効にします",
    keep: "Run が終わったあともデータを残す",
    keepHelp:
      "オフのときは、Run ごとに空の状態から始まります。オンにすると、ワークスペースとエージェントの組ごとに保存版を 1 つ持ちます。2 つの Run が同じ版から始めた場合、後から保存しようとした Run には競合が伝わり、先の保存が上書きされることはありません。",
    enable: "保存して有効にする",
    done: "プラグインを有効にしました。",
  },
);

/** The one way a Plugin becomes usable: a person decides to keep this copy. */
export function EnableDialog({
  plugin,
  close,
}: {
  plugin: Plugin;
  close: () => void;
}) {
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
}
