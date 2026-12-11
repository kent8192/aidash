import { useI18n } from "../ui";
import type { Departure } from "../generated/models";
import { groupDepartures, type PlaybookPlanView } from "./playbook-plan";

/** "as written" or "adapted", as the Thread used its Playbooks. */
export function playbookUseLabel(
  use: string,
  t: (key: string) => string,
): string {
  if (use === "as_written") return t("playbookAsWritten");
  if (use === "adapted") return t("playbookAdapted");
  return use;
}

function PlanChange({ departure }: { departure: Departure }) {
  const { t } = useI18n();
  return (
    <li className="grid gap-0.5">
      <p className="text-sm">{departure.description}</p>
      {departure.reason && (
        <p className="text-xs text-muted-foreground">
          {t("playbookReason")}: {departure.reason}
        </p>
      )}
    </li>
  );
}

/** The Graph View's Playbook panel: every departure, by Playbook and Task. */
export function PlaybookPlanPanel({ plan }: { plan: PlaybookPlanView }) {
  const { t } = useI18n();
  const groups = groupDepartures(plan);
  const several = plan.items.length > 1;
  return (
    <section
      aria-label={t("playbookPlanPanel")}
      className="grid gap-2 rounded border p-3 text-sm"
    >
      <h4 className="font-semibold">{t("playbookPlanPanel")}</h4>
      <ul aria-label={t("playbookPlanItems")} className="grid gap-0.5">
        {plan.items.map((item) => (
          <li key={item.id + "@" + item.version}>
            <span className="font-medium">{item.name}</span>{" "}
            <span className="font-mono text-xs text-muted-foreground">
              {item.version}
            </span>{" "}
            · {playbookUseLabel(plan.use, t)}
          </li>
        ))}
      </ul>
      {groups.length === 0 && (
        <p className="text-xs text-muted-foreground">
          {t("playbookNoDepartures")}
        </p>
      )}
      {groups.map((group) => (
        <div
          key={JSON.stringify([
            group.playbook.id,
            group.playbook.version,
            group.task,
          ])}
          className="grid gap-1 rounded border border-border p-2"
        >
          {several && (
            <h5 className="font-medium">
              {plan.items.find(
                (item) =>
                  item.id === group.playbook.id &&
                  item.version === group.playbook.version,
              )?.name ?? group.playbook.id}{" "}
              <span className="font-mono text-xs text-muted-foreground">
                {group.playbook.version}
              </span>
            </h5>
          )}
          <h6 className="text-xs font-medium text-muted-foreground">
            {group.task
              ? t("playbookTask") + " · " + group.task
              : t("playbookPlanOther")}
          </h6>
          {(group.changes.length > 0 || group.statuses.length > 0) && (
            <ul className="grid gap-1">
              {group.changes.map((departure) => (
                <PlanChange key={departure.key} departure={departure} />
              ))}
              {group.statuses.map(({ task, status }) => (
                <li key={task} className="text-sm">
                  {t(
                    status === "left_out"
                      ? "playbookLeftOut"
                      : "playbookNotStarted",
                  )}
                </li>
              ))}
            </ul>
          )}
          {group.filled.length > 0 && (
            <div className="grid gap-1">
              <p className="text-xs font-medium">{t("playbookSeatsFilled")}</p>
              <ul className="grid gap-1">
                {group.filled.map((departure) => (
                  <li key={departure.key} className="text-sm">
                    {departure.description || departure.key}
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      ))}
    </section>
  );
}

/** The Card's one line: Playbook, use and the number of departures. */
export function playbookCardLine(
  plan: PlaybookPlanView | null | undefined,
  t: (key: string) => string,
): string | null {
  if (!plan?.items?.length) return null;
  const names = plan.items.map((item) => item.name).join(", ");
  const count = plan.departures.length;
  return (
    t("playbook") +
    ": " +
    names +
    " · " +
    playbookUseLabel(plan.use, t) +
    (count > 0 ? " · " + count + " " + t("playbookDepartures") : "")
  );
}
