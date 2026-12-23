import { expect, type Locator } from "@playwright/test";

export async function expectSvgFitted(canvas: Locator) {
  await expect
    .poll(async () =>
      canvas.evaluate((element) => {
        const host = element.getBoundingClientRect();
        let left = Math.max(0, host.left),
          top = Math.max(0, host.top);
        let right = Math.min(innerWidth, host.right),
          bottom = Math.min(innerHeight, host.bottom);
        for (
          let parent = element.parentElement;
          parent;
          parent = parent.parentElement
        ) {
          const style = getComputedStyle(parent);
          const rect = parent.getBoundingClientRect();
          if (/(auto|hidden|scroll|clip)/.test(style.overflowX)) {
            left = Math.max(left, rect.left + parent.clientLeft);
            right = Math.min(
              right,
              rect.left + parent.clientLeft + parent.clientWidth,
            );
          }
          if (/(auto|hidden|scroll|clip)/.test(style.overflowY)) {
            top = Math.max(top, rect.top + parent.clientTop);
            bottom = Math.min(
              bottom,
              rect.top + parent.clientTop + parent.clientHeight,
            );
          }
        }
        const shapes = [
          ...element.querySelectorAll(
            "[data-camera] circle, [data-camera] path, [data-camera] text",
          ),
        ].map((shape) => shape.getBoundingClientRect());
        const bounds = {
          left: Math.min(...shapes.map((shape) => shape.left)),
          right: Math.max(...shapes.map((shape) => shape.right)),
          top: Math.min(...shapes.map((shape) => shape.top)),
          bottom: Math.max(...shapes.map((shape) => shape.bottom)),
        };
        const errors: string[] = [];
        const shorter = Math.min(right - left, bottom - top);
        const padding = Math.min(shorter / 4, shorter < 360 ? 16 : 36);
        if (
          bounds.left < left + padding - 1 ||
          bounds.right > right - padding + 1 ||
          bounds.top < top + padding - 1 ||
          bounds.bottom > bottom - padding + 1
        )
          errors.push(
            `outside visible canvas padding: ${JSON.stringify({ bounds, viewport: { left, top, right, bottom } })}`,
          );
        if (
          Math.abs((bounds.left + bounds.right - left - right) / 2) > 1 ||
          Math.abs((bounds.top + bounds.bottom - top - bottom) / 2) > 1
        )
          errors.push(
            `visual bounds are not centered: ${JSON.stringify({ bounds, viewport: { left, top, right, bottom } })}`,
          );
        return errors;
      }),
    )
    .toEqual([]);
}
