import { violationText, type Violation } from "./playbook";

export function ViolationList({
  violations,
  label,
}: {
  violations: Violation[];
  label: string;
}) {
  if (!violations.length) return null;
  return (
    <ul aria-label={label} className="text-xs text-destructive">
      {violations.map((violation, index) => (
        <li key={index}>
          {violation.path || "/"}: {violationText(violation)}
        </li>
      ))}
    </ul>
  );
}
