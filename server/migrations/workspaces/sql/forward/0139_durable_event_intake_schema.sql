-- Reinhardt has no typed operation to bind an existing sequence as a column default.
ALTER TABLE duty_events ALTER COLUMN seq SET DEFAULT nextval('duty_events_seq');
ALTER SEQUENCE duty_events_seq OWNED BY duty_events.seq;
