import { useQuery } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import { formatNames } from "../format";
import { memberName } from "../people";
import { localized, useCopy, useI18n } from "../ui";
import { useTenant } from "./context";
import { administers } from "./model";

const text = localized(
  { more: (count: number) => `${count} more` },
  { more: (count) => `ほか ${count} 人` },
);

/** Names whom to ask, for those who cannot do something themselves. */
export const Administrators = ({
  children,
}: {
  children: (names: string) => ReactNode;
}) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { tenant } = useTenant();
  const members = useQuery(queries.tenantMembers(tenant.id));
  return (
    <Loaded query={members}>
      {(all) =>
        children(
          formatNames(
            all.filter(({ role }) => administers(role)).map(memberName),
            locale,
            copy.more,
          ),
        )
      }
    </Loaded>
  );
};
