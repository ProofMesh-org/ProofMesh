CREATE TABLE runtime_settings(name TEXT PRIMARY KEY,value TEXT,version INTEGER);
INSERT INTO runtime_settings VALUES('fixture','synthetic',1);
CREATE TABLE global_notices(id INTEGER PRIMARY KEY,publisher TEXT,request_key TEXT,audience TEXT,body TEXT,level TEXT,public INTEGER,action TEXT,created_at REAL,starts_at REAL);
INSERT INTO global_notices VALUES(55,'fixture','notice','agent','sample','info',0,'inform',1.0,1.0);
CREATE TABLE proposal_attempts(member_key TEXT,created_at REAL);
INSERT INTO proposal_attempts VALUES('重复',1.25),('重复',1.25);
CREATE TABLE verifier_workers(worker_id TEXT,member_id TEXT,backend TEXT,last_heartbeat_at REAL,hardware TEXT);
INSERT INTO verifier_workers VALUES('active','current','lean',2,'{"cores":4}'),('anonymous',NULL,'lean',3,'null');
