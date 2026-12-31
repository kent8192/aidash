import { useQuery } from "@tanstack/react-query";
import { api } from "../api/client";
import { registry } from "../api/queries";
import type { Model } from "../api/types";
import { Facts } from "../components/patterns";
import { nameIn } from "../format";
import { Actions, RemoveButton } from "../registry/actions";
import { useTenant } from "../tenants/context";
import { useCopy } from "../ui";
import { connectionCopy } from "./copy";

/** What pays for a Model: a Connection by its name, the person's Plan, or nobody. */
export const usePayer = (): ((model: Model) => string) => {
  const copy = useCopy(connectionCopy);
  const { tenant } = useTenant();
  const connections = useQuery(registry.connections(tenant.id)).data;
  return ({ source }) =>
    !source
      ? copy.nobody
      : source.kind === "chatgpt_plan"
        ? copy.plan
        : nameIn(
            connections,
            source.connection_id,
            ({ name }) => name,
            copy.gone,
          );
};

export const ModelDetails = ({ model }: { model: Model }) => {
  const copy = useCopy(connectionCopy);
  const { tenant, administers } = useTenant();
  const payer = usePayer();
  return (
    <>
      <Facts
        items={[
          [copy.slug, model.slug, true],
          [copy.provider, model.provider],
          [copy.payer, payer(model)],
        ]}
      />
      {administers && (
        <Actions>
          <RemoveButton
            name={model.label}
            label={copy.removeModel}
            kinds={["models"]}
            remove={() => api.models.remove(tenant.id, model.id)}
          >
            <p>{copy.removeModelBody}</p>
          </RemoveButton>
        </Actions>
      )}
    </>
  );
};
