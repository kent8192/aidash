import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useId } from "react";
import { queries } from "../api/queries";
import { Hint } from "../components/patterns";
import { EngineSetup } from "../setup/engine-setup";
import { useTenant } from "../tenants/context";
import { localized, useCopy } from "../ui";

const text = localized(
  {
    title: "First, choose what thinks",
    body: "The Configurator needs an engine to run on. What you set up here also serves the Agents of this Tenant.",
    works: "The Configurator has an engine. Write what you need below.",
  },
  {
    title: "まず、動かすエンジンを選びます",
    body: "Configurator を動かすにはエンジンが必要です。ここで設定したものは、このテナントのエージェントも使えます。",
    works: "Configurator を動かせるようになりました。下に書いてください。",
  },
);

/** Sets up the first engine of a Tenant, right where it is missing. */
export function BootstrapCard() {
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
}
