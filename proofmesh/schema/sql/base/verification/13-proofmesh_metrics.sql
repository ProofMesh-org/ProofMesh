CREATE TABLE IF NOT EXISTS proofmesh_metrics (
    name TEXT NOT NULL, labels TEXT NOT NULL, value DOUBLE PRECISION NOT NULL,
    PRIMARY KEY(name,labels)
);
