// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { useMemo } from "react";
import { encode } from "uqr";

/** Scanners need this much empty space around the code. */
const QUIET = 4;

/** An address as a QR code. It is drawn here, so nobody else learns it. */
export const QrCode = ({ value, label }: { value: string; label: string }) => {
  const { size, path } = useMemo(() => {
    const { data, size } = encode(value, { border: QUIET });
    const path = data
      .flatMap((row, y) =>
        row.map((dark, x) => (dark ? `M${x} ${y}h1v1h-1z` : "")),
      )
      .join("");
    return { size, path };
  }, [value]);
  return (
    <svg
      role="img"
      aria-label={label}
      viewBox={`0 0 ${size} ${size}`}
      shapeRendering="crispEdges"
      // Dark on light in both themes: many scanners read nothing else.
      className="size-44 rounded-md border border-border bg-white"
    >
      <path d={path} fill="#000" />
    </svg>
  );
};
