import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useId } from "react";
import { queries } from "../api/queries";
import { Hint } from "../components/patterns";
import { EngineSetup } from "../setup/engine-setup";
import { useTenant } from "../tenants/context";
import { localized, useCopy } from "../ui";

const text = localized(
  {
    title: "Configure an execution engine first",
    body: "The Configurator needs a Model or External Agent to run. The engine you configure here becomes available to all Agents in this Tenant.",
    works: "Engine ready. Type your configuration request below.",
  },
  {
    title: "最初に実行エンジンを設定してください",
    body: "Configurator の実行にはモデルまたは外部エージェントが必要です。ここで設定したエンジンはテナント内のエージェントでも利用できます。",
    works: "エンジンの準備が完了しました。下の入力欄から設定を指示できます。",
  },
);

/** Sets up the first engine of a Tenant, right where it is missing. */
export const BootstrapCard = () => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const id = useId();
  const options = queries.configuratorStatus(tenant.id);
  const status = useQuery(options);
  return (
    <section
      aria-labelledby={id}
      className="grid min-w-0 gap-4 rounded-md border border-brand-line bg-surface p-3.5"
    >
      <header className="grid gap-1">
        <h3 id={id} className="text-[13px] font-semibold">
          {copy.title}
        </h3>
        <Hint>{copy.body}</Hint>
      </header>
      {status.data?.ready ? (
        <Hint role="status" className="text-success">
          {copy.works}
        </Hint>
      ) : (
        <EngineSetup ready={() => void client.invalidateQueries(options)} />
      )}
    </section>
  );
};
