import { useMemo } from "react";
import { Loaded } from "../../components/form";
import { useNow } from "../../use-now";
import type { Picked } from "./canvas";
import { castOf } from "./cast";
import { Details } from "./details";
import { DetailsPlace } from "./details-place";
import { tell, type Records } from "./story";
import type { useFeed } from "./use-feed";
import { useWords } from "./words";

type PaneProps = {
  picked: Picked;
  setPicked: (picked: Picked | null) => void;
  pane: HTMLElement | null;
};

/** The live details of a Run for a view that does not follow the Task itself. */
export const RunPane = ({
  feed,
  ...props
}: PaneProps & { feed: ReturnType<typeof useFeed> }) => {
  const { timeline, records } = feed;
  return (
    <DetailsPlace
      pane={props.pane}
      raised
      setRaised={(raised) => !raised && props.setPicked(null)}
    >
      {records ? (
        <LiveDetails records={records} {...props} />
      ) : (
        <div className="p-4">
          <Loaded query={timeline}>{() => null}</Loaded>
        </div>
      )}
    </DetailsPlace>
  );
};

const LiveDetails = ({
  records,
  picked,
  setPicked,
}: PaneProps & { records: Records }) => {
  const story = useMemo(() => tell(records), [records]);
  const cast = useMemo(() => castOf(story), [story]);
  const words = useWords(story);
  const live = story.closed === null;
  const now = useNow(live ? 1_000 : 60_000);
  return (
    <Details
      key={"id" in picked ? picked.id : picked.event.id}
      picked={picked}
      story={story}
      cast={cast}
      words={words}
      at={live ? Math.max(now, story.until) : story.until}
      live={live}
      pick={setPicked}
      goTo={(event) => setPicked({ event })}
      close={() => setPicked(null)}
    />
  );
};
