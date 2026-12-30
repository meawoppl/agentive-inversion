CREATE TABLE connector_calendar_operations (
    connection_id uuid NOT NULL REFERENCES connector_connections(id),
    request_key text NOT NULL,
    account_id uuid NOT NULL REFERENCES google_accounts(id),
    request_hash text NOT NULL,
    request_json text NOT NULL,
    status text NOT NULL CHECK (status IN ('pending','succeeded','failed')),
    result_json text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(connection_id, request_key)
);
