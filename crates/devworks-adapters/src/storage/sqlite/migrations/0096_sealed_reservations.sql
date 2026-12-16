-- Previous adapters stored reservations under the experiment run. Index them once
-- in the common immutable ledger. A legacy split opened more than once stays spent.
WITH registrations AS (
    SELECT project_id, run_id,
           replace(json_extract(body,'$.preregistration.bindings.sealedSplitManifestDigest'),'sha256:','') AS split,
           json_extract(body,'$.preregistration.preregistrationDigest') AS binding
    FROM eval_evidence WHERE evidence_key='sealed_comparison/preregistration'
)
INSERT INTO eval_evidence(project_id,run_id,evidence_key,body)
SELECT project_id,'sealed-comparison-spent-split-ledger','sealed/reservation/' || split,
       CASE WHEN count(*)=1 THEN json_object('family','adapter','run',min(run_id),'binding',min(binding))
            ELSE json_object('conflictingLegacyReservations',1) END
FROM registrations GROUP BY project_id,split;
