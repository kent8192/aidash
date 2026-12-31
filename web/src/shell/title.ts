import { createContext, useContext, useEffect } from "react";

export const TitleContext = createContext<(title: string | null) => void>(
  () => {},
);
/** Names what a screen shows, such as one Task, in the title of the window. */
export const useScreenTitle = (title: string): void => {
  const show = useContext(TitleContext);
  useEffect(() => {
    show(title);
    return () => show(null);
  }, [show, title]);
};
