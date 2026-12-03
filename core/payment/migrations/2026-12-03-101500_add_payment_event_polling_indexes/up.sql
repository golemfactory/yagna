CREATE INDEX pay_debit_note_event_owner_timestamp_idx
    ON pay_debit_note_event (owner_id, timestamp);

CREATE INDEX pay_invoice_event_owner_timestamp_idx
    ON pay_invoice_event (owner_id, timestamp);
