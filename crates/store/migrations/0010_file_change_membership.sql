-- Checkpoint membership is independent of the physical write and restore order.
-- Ordinary changes become visible when applied; a wake checkpoint can adopt them later.
ALTER TABLE file_change ADD COLUMN attributed_gseq INTEGER;
ALTER TABLE file_change ADD COLUMN checkpoint_gseq INTEGER GENERATED ALWAYS AS (
    COALESCE(attributed_gseq, CASE WHEN phase = 'applied' THEN completed_gseq END, prepared_gseq)
) VIRTUAL;

-- Preserve existing attribution, and recover the original apply sequence of restored rows.
UPDATE file_change AS fc
SET attributed_gseq = MAX(
    fc.prepared_gseq,
    COALESCE(CASE WHEN fc.phase = 'applied' THEN fc.completed_gseq ELSE (
        SELECT max(e.gseq) FROM event e JOIN event source ON source.gseq = fc.prepared_gseq
        WHERE e.stream_id = source.stream_id AND e.gseq > fc.prepared_gseq AND e.gseq < fc.completed_gseq
          AND e.type = 'file.change' AND json_extract(e.payload_json, '$.phase') = 'applied'
          AND json_extract(e.payload_json, '$.change_id') = fc.id
    ) END, 0),
    COALESCE((SELECT json_extract(j.result_json, '$.checkpoint_cut') FROM job j
        WHERE j.id = json_extract(fc.metadata_json, '$.bridge_job_id')
          AND json_extract(j.result_json, '$.attribution') = 'assigned'), 0)
)
WHERE fc.phase IN ('applied', 'restored');
