/** Hands bytes to the browser's download, under the last part of `name`. */
export const saveFile = (
  bytes: ArrayBuffer,
  name: string,
  mediaType: string,
) => {
  // Downloads never render, whatever type the file claims.
  const url = URL.createObjectURL(new Blob([bytes], { type: mediaType }));
  const link = document.createElement("a");
  link.href = url;
  link.download = name.split("/").pop() || name;
  link.click();
  // Revoking at once can cancel the download that the click just queued.
  setTimeout(() => URL.revokeObjectURL(url), 60_000);
};
