
CREATE OR REPLACE FUNCTION add_tokens(a NUMERIC, b NUMERIC) RETURNS NUMERIC
LANGUAGE SQL IMMUTABLE AS $$
    SELECT COALESCE(a, 0) + COALESCE(b, 0);
$$;

CREATE OR REPLACE FUNCTION pm_json_valid(doc TEXT) RETURNS BOOLEAN
LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    IF doc IS NULL THEN
        RETURN FALSE;
    END IF;
    PERFORM doc::jsonb;
    RETURN TRUE;
EXCEPTION WHEN invalid_text_representation THEN
    RETURN FALSE;
END;
$$;

CREATE OR REPLACE FUNCTION pm_json_extract_jsonb(doc TEXT, path TEXT) RETURNS JSONB
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    root JSONB;
    parts TEXT[];
BEGIN
    IF doc IS NULL OR path IS NULL THEN
        RETURN NULL;
    END IF;
    BEGIN
        root := doc::jsonb;
    EXCEPTION WHEN invalid_text_representation THEN
        RETURN NULL;
    END;
    IF path = '$' THEN
        RETURN root;
    END IF;
    IF left(path, 2) = '$.' THEN
        parts := string_to_array(substring(path FROM 3), '.');
    ELSE
        parts := string_to_array(path, '.');
    END IF;
    RETURN jsonb_extract_path(root, VARIADIC parts);
END;
$$;

CREATE OR REPLACE FUNCTION pm_json_text(doc TEXT, path TEXT) RETURNS TEXT
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    val JSONB;
    t TEXT;
BEGIN
    val := pm_json_extract_jsonb(doc, path);
    IF val IS NULL THEN
        RETURN NULL;
    END IF;
    t := jsonb_typeof(val);
    IF t = 'null' THEN
        RETURN NULL;
    ELSIF t = 'string' THEN
        RETURN val #>> '{}';
    ELSIF t = 'boolean' THEN
        RETURN CASE WHEN val = 'true'::jsonb THEN 'true' ELSE 'false' END;
    ELSE
        RETURN val::text;
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION pm_json_num(doc TEXT, path TEXT) RETURNS DOUBLE PRECISION
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    val JSONB;
    t TEXT;
BEGIN
    val := pm_json_extract_jsonb(doc, path);
    IF val IS NULL THEN
        RETURN NULL;
    END IF;
    t := jsonb_typeof(val);
    IF t = 'number' THEN
        RETURN (val::text)::double precision;
    ELSIF t = 'boolean' THEN
        RETURN CASE WHEN val = 'true'::jsonb THEN 1.0 ELSE 0.0 END;
    ELSIF t = 'string' THEN
        BEGIN
            RETURN (val #>> '{}')::double precision;
        EXCEPTION WHEN invalid_text_representation THEN
            RETURN NULL;
        END;
    END IF;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION pm_json_bool_int(doc TEXT, path TEXT) RETURNS INTEGER
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    val JSONB;
    t TEXT;
BEGIN
    val := pm_json_extract_jsonb(doc, path);
    IF val IS NULL THEN
        RETURN NULL;
    END IF;
    t := jsonb_typeof(val);
    IF t = 'boolean' THEN
        RETURN CASE WHEN val = 'true'::jsonb THEN 1 ELSE 0 END;
    ELSIF t = 'number' THEN
        RETURN CASE WHEN (val::text)::double precision <> 0 THEN 1 ELSE 0 END;
    END IF;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION pm_json_type(doc TEXT, path TEXT DEFAULT '$') RETURNS TEXT
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    val JSONB;
    t TEXT;
BEGIN
    val := pm_json_extract_jsonb(doc, path);
    IF val IS NULL THEN
        RETURN NULL;
    END IF;
    t := jsonb_typeof(val);
    IF t = 'boolean' THEN
        RETURN CASE WHEN val = 'true'::jsonb THEN 'true' ELSE 'false' END;
    ELSIF t = 'string' THEN
        RETURN 'text';
    ELSIF t = 'number' THEN
        RETURN CASE WHEN position('.' IN val::text) > 0 OR position('e' IN lower(val::text)) > 0 THEN 'real' ELSE 'integer' END;
    END IF;
    RETURN t;
END;
$$;

CREATE OR REPLACE FUNCTION pm_json_array_length(doc TEXT) RETURNS INTEGER
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    val JSONB;
BEGIN
    IF doc IS NULL THEN
        RETURN 0;
    END IF;
    BEGIN
        val := doc::jsonb;
    EXCEPTION WHEN invalid_text_representation THEN
        RETURN 0;
    END;
    IF jsonb_typeof(val) = 'array' THEN
        RETURN jsonb_array_length(val);
    END IF;
    RETURN 0;
END;
$$;

CREATE OR REPLACE FUNCTION pm_json_each(doc TEXT, path TEXT DEFAULT NULL)
RETURNS TABLE(key TEXT, value TEXT, type TEXT)
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    target JSONB;
    t TEXT;
BEGIN
    target := CASE WHEN path IS NULL THEN pm_json_extract_jsonb(doc, '$')
                   ELSE pm_json_extract_jsonb(doc, path) END;
    IF target IS NULL THEN
        RETURN;
    END IF;
    t := jsonb_typeof(target);
    IF t = 'array' THEN
        RETURN QUERY
        SELECT (elem.ord - 1)::text AS key,
               CASE
                   WHEN jsonb_typeof(elem.val) = 'null' THEN NULL
                   WHEN jsonb_typeof(elem.val) = 'string' THEN elem.val #>> '{}'
                   ELSE elem.val::text
               END AS value,
               CASE
                   WHEN jsonb_typeof(elem.val) = 'boolean' THEN CASE WHEN elem.val = 'true'::jsonb THEN 'true' ELSE 'false' END
                   WHEN jsonb_typeof(elem.val) = 'string' THEN 'text'
                   WHEN jsonb_typeof(elem.val) = 'number' THEN 'integer'
                   ELSE jsonb_typeof(elem.val)
               END AS type
        FROM jsonb_array_elements(target) WITH ORDINALITY AS elem(val, ord);
    ELSIF t = 'object' THEN
        RETURN QUERY
        SELECT kv.k AS key,
               CASE
                   WHEN jsonb_typeof(kv.v) = 'null' THEN NULL
                   WHEN jsonb_typeof(kv.v) = 'string' THEN kv.v #>> '{}'
                   ELSE kv.v::text
               END AS value,
               CASE
                   WHEN jsonb_typeof(kv.v) = 'boolean' THEN CASE WHEN kv.v = 'true'::jsonb THEN 'true' ELSE 'false' END
                   WHEN jsonb_typeof(kv.v) = 'string' THEN 'text'
                   WHEN jsonb_typeof(kv.v) = 'number' THEN 'integer'
                   ELSE jsonb_typeof(kv.v)
               END AS type
        FROM jsonb_each(target) AS kv(k, v);
    END IF;
END;
$$;
