# A Run in a shared Outage sleeps until it is its turn

Decided on 2026-12-14 for #1709. The hand-over of an unused turn was added on 2026-12-23.

This amends ADR 0184. Its rule to persist wake obligations was implemented as a 30-second poll: every Run waiting on a shared Outage woke, took a lease, recorded a wait event and went back to sleep. An 8.5-hour plan-allowance Outage on the OCR benchmark rig added 45,000 events and kept the activation stream backlog growing.

A waiting Run now sleeps until it is its turn: the Outage has ended, it is the representative and the retry is due, or it holds an unused place in the current release group. The side that changes the Outage names whose turn comes next and wakes only those Runs in the same transaction: the first release group on recovery, the Run that takes a freed place, and the next representative when the current one is cancelled, paused or leaves. The next representative is the member that joined earliest; first-come election is gone. The wake check reads the Outage and answers only whether it is this Run's turn; it does not compare versions, which would wake every member. A wake that finds it is not the Run's turn writes nothing to the Run.

A representative may never start its probe, because it also waits for another dependency or its worker stopped. Thirty seconds after the probe was due, or after the lease of a running probe expired, a sweep on each Node hands the turn to the next member and wakes it. A member that missed its turn comes last until every other member had one, so two stuck members cannot pass the turn between them. The same sweep takes back a release place that made no call for a minute.

As a safety net each Run also wakes at its dependency's own retry interval from ADR 0184: 30 seconds for Pods and Runners, five minutes for other services, hourly for plan allowances. No wake is later than the 24-hour bound of ADR 0184, at which the Run stops waiting. We rejected a shorter shared poll because the Outage already records whose turn it is, so polling adds load without making takeover faster.
