CREATE FUNCTION public.stamp_task_updated_at() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        NEW.updated_at := NEW.created_at;
    ELSIF NEW IS DISTINCT FROM OLD THEN
        NEW.updated_at := GREATEST(NEW.created_at, OLD.updated_at, clock_timestamp());
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER stamp_task_updated_at
BEFORE INSERT OR UPDATE ON public.tasks
FOR EACH ROW EXECUTE FUNCTION public.stamp_task_updated_at();
