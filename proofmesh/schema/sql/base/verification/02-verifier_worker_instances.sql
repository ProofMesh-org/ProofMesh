CREATE TABLE IF NOT EXISTS verifier_worker_instances (
    worker_id TEXT NOT NULL, instance_id TEXT NOT NULL, generation INTEGER NOT NULL,
    PRIMARY KEY(worker_id, generation), UNIQUE(worker_id, instance_id)
);
