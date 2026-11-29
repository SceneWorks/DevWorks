-- Rubric manifests, votes and human verdicts are immutable. Project erasure uses the existing purge owner.
CREATE TABLE eval_evidence (
 project_id TEXT NOT NULL REFERENCES projects,
 run_id TEXT NOT NULL,
 evidence_key TEXT NOT NULL,
 body TEXT NOT NULL CHECK(json_valid(body) AND length(CAST(body AS BLOB))<=1048576),
 configuration TEXT,
 agreed INTEGER,
 blind INTEGER,
 CHECK((configuration IS NULL AND agreed IS NULL AND blind IS NULL) OR
       (configuration IS NOT NULL AND length(configuration)=64 AND agreed IS NOT NULL AND agreed IN (0,1) AND blind IS NOT NULL AND blind IN (0,1))),
 PRIMARY KEY(project_id,run_id,evidence_key)
) STRICT;
CREATE INDEX rubric_calibration ON eval_evidence(project_id,configuration,agreed,blind)
 WHERE configuration IS NOT NULL;
CREATE TRIGGER eval_evidence_immutable BEFORE UPDATE ON eval_evidence
 BEGIN SELECT RAISE(ABORT,'evaluation evidence is immutable'); END;
CREATE TRIGGER eval_evidence_delete BEFORE DELETE ON eval_evidence
 WHEN NOT project_purge_allowed('eval_evidence',json_array(OLD.project_id,OLD.run_id,OLD.evidence_key),'Delete')
 BEGIN SELECT RAISE(ABORT,'evaluation evidence is immutable'); END;
