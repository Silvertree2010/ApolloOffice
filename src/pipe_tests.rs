#[cfg(test)]
mod t {
    use super::*;
    #[cfg(unix)]
    use crate::test_support::{lock_provider_command_env, EnvVarGuard, TempDirGuard};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn scheduler_ci_hold_rechecks_marker_after_remote_observation() {
        for mutation in ["none", "replace", "remove", "malformed", "db_error"] {
            let a = std::sync::Arc::new(crate::app::App::new(
                crate::db::Db::mem(),
                std::env::temp_dir(),
                1,
                "x".into(),
            ));
            a.db.ks("cired:o/r", &json!({"sha":"a".repeat(40)}));
            let held = red_with(&a, "o/r", "local", || {
                match mutation {
                    "replace" => a.db.ks("cired:o/r", &json!({"sha":"b".repeat(40)})),
                    "remove" => a.db.kd("cired:o/r"),
                    "malformed" => {
                        a.db.run("update kv set v='{' where k='cired:o/r'", pa![]);
                    }
                    "db_error" => {
                        a.db.run("drop table kv", pa![]);
                    }
                    _ => {}
                }
                std::future::ready(json!({"s":"b".repeat(40)}))
            })
            .await;
            assert_eq!(held, mutation != "none", "{mutation}");
        }
    }

    #[tokio::test]
    async fn scheduler_cache_is_bound_to_exact_holds_and_latest_generation() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let first = json!({"sha":"a".repeat(40),"t":1});
        let head = json!({"s":"b".repeat(40)});
        a.db.ks("cired:o/r", &first);
        assert!(!red_with(&a, "o/r", "local", || std::future::ready(head.clone())).await);
        assert!(!red_with(&a, "o/r", "local", || {
            panic!("unchanged snapshot should use cached proof");
            #[allow(unreachable_code)]
            std::future::ready(Value::Null)
        }).await);
        // Same failing SHA with a new failure receipt must be observed again.
        a.db.ks("cired:o/r", &json!({"sha":"a".repeat(40),"t":2}));
        assert!(red_with(&a, "o/r", "local", || std::future::ready(json!({"s":"a".repeat(40)}))).await);
        // A generic manual observation cannot authorize a scheduler hold.
        let manual = crate::gh::begin_head_observation(&a, "o/r");
        assert!(crate::gh::publish_head_observation(&a, "o/r", manual, &head));
        assert!(red_with(&a, "o/r", "local", || std::future::ready(Value::Null)).await);
        // A later in-flight observation supersedes the remote result.
        assert!(red_with(&a, "o/r", "local", || {
            crate::gh::begin_head_observation(&a, "o/r");
            std::future::ready(head.clone())
        }).await);
        assert!(!red_with(&a, "o/r", "local", || std::future::ready(head.clone())).await);
    }

    #[tokio::test]
    async fn failed_ci_receipt_write_blocks_admission_until_persisted() {
        let path = std::env::temp_dir().join(format!("apollo-ci-receipt-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(), path.clone(), 1, "x".into(),
        ));
        a.db.run("insert into hs(id,on_) values('local',1)", pa![]);
        a.db.run("insert into rp(full,ci) values('o/r','true'),('o/other','true'),('o/legacy','true')", pa![]);
        let timestamp = crate::db::now();
        a.db.run(
            "insert into jobs(id,repo,kind,st,t0,t1) values(1,'o/r','fix','ready',?,?),(2,'o/other','fix','ready',?,?)",
            pa![timestamp, timestamp, timestamp, timestamp],
        );
        // A missing durable update timestamp is invalid, not a legacy success case.
        a.db.run(
            "insert into jobs(id,repo,kind,st,t0) values(3,'o/legacy','fix','ready',?)",
            pa![timestamp],
        );
        let marker = json!({"sha":"a".repeat(40),"t":1});
        a.db.0.lock().unwrap().execute_batch(
            "create trigger fail_ci_receipt before insert on kv
             when new.k='cired:o/r' begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(record_ci_failure(&a, "o/r", "", &marker).is_err());
        assert!(a.db.kg("cired:o/r").is_null());
        assert!(red_with(&a, "o/r", "local", || std::future::ready(Value::Null)).await);
        assert!(!admit(&a, "o/r", "local", 1));
        assert!(a.db.observe_retry(3).is_err());
        assert!(!admit(&a, "o/legacy", "local", 3));
        assert_eq!(a.db.n("select count(*) from job_schedule where job=3", pa![]), 0);
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
        assert!(a.lk.lock().unwrap().is_empty());
        assert!(clear_prepared_ci_markers_with(&a, "o/r", "local", &"b".repeat(40), || {
            std::future::ready(json!({"s":"b".repeat(40)}))
        }).await.is_err());
        assert!(admit(&a, "o/other", "local", 2));
        a.db.run("drop trigger fail_ci_receipt", pa![]);
        assert!(red_with(&a, "o/r", "local", || std::future::ready(json!({"s":"a".repeat(40)}))).await);
        assert_eq!(a.db.kg("cired:o/r"), marker);
        assert!(a.pending_ci_holds.lock().unwrap().is_empty());
        assert!(!admit(&a, "o/r", "local", 1));
        // A fresh observation is required after the cache's current HEAD
        // matches the failed SHA; invalidate it explicitly for this control.
        crate::gh::begin_head_observation(&a, "o/r");
        assert!(!red_with(&a, "o/r", "local", || std::future::ready(json!({"s":"b".repeat(40)}))).await);
        assert!(record_ci_admission(&a, "o/r", "", 1, &[], || {}).unwrap());
        assert!(!ci_storage_pending(&a, "o/r"));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn ci_hold_journal_survives_app_restart_and_rejects_corruption() {
        let path = std::env::temp_dir().join(format!("apollo-ci-journal-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        let marker = json!({"sha":"a".repeat(40),"t":1});
        let scoped = json!({"sha":"b".repeat(40),"t":2});
        {
            let db = crate::db::Db::open(&file).unwrap();
            db.run("insert into rp(full,ci) values('o/r','true')", pa![]);
            db.run("insert into jobs(id,repo,kind,st) values(1,'o/r','fix','ready')", pa![]);
            let a = std::sync::Arc::new(crate::app::App::new(db, path.clone(), 1, "x".into()));
            a.db.run("create trigger fail_ci_journal before insert on kv when new.k glob 'cired:*' begin select raise(abort,'injected'); end", pa![]);
            assert!(record_ci_failure(&a, "o/r", "", &marker).is_err());
            assert!(record_ci_failure(&a, "o/r", "@host", &scoped).is_err());
            assert!(ci_hold_journal(&a, "o/r").is_file());
            assert!(a.db.kg("cired:o/r").is_null());
        }
        {
            let db = crate::db::Db::open(&file).unwrap();
            let a = std::sync::Arc::new(crate::app::App::new(db, path.clone(), 1, "x".into()));
            assert!(a.pending_ci_holds.lock().unwrap().is_empty());
            assert!(ci_storage_pending(&a, "o/r"));
            assert!(!admit(&a, "o/r", "local", 1));
            assert!(a.lk.lock().unwrap().is_empty());
            a.db.run("drop trigger fail_ci_journal", pa![]);
            assert!(red_with(&a, "o/r", "local", || std::future::ready(json!({"s":"a".repeat(40)}))).await);
            assert_eq!(a.db.kg("cired:o/r"), marker);
            assert_eq!(a.db.kg("cired:o/r@host"), scoped);
            assert!(!ci_storage_pending(&a, "o/r"));
            assert!(!admit(&a, "o/r", "local", 1));
            // A damaged journal is not evidence that the repo is safe.
            let journal = ci_hold_journal(&a, "o/r");
            std::fs::write(&journal, b"{broken").unwrap();
            assert!(ci_storage_pending(&a, "o/r"));
            assert!(red_with(&a, "o/r", "local", || std::future::ready(json!({"s":"c".repeat(40)}))).await);
            assert!(!admit(&a, "o/r", "local", 1));
            assert_eq!(std::fs::read(&journal).unwrap(), b"{broken");
            assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
            std::fs::remove_file(journal).unwrap();
            crate::gh::begin_head_observation(&a, "o/r");
            assert!(!red_with(&a, "o/r", "local", || std::future::ready(json!({"s":"c".repeat(40)}))).await);
            assert!(record_ci_admission(&a, "o/r", "", 1, &[], || {}).unwrap());
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn identical_ci_hold_recreation_invalidates_cached_and_inflight_evidence() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let marker = json!({"sha":"a".repeat(40),"t":1});
        let head = json!({"s":"b".repeat(40)});
        a.db.ks("cired:o/r", &marker);
        assert!(!red_with(&a, "o/r", "local", || std::future::ready(head.clone())).await);
        a.db.ks("cired:o/r", &marker);
        assert!(red_with(&a, "o/r", "local", || std::future::ready(Value::Null)).await);
        assert!(red_with(&a, "o/r", "local", || {
            a.db.kd("cired:o/r");
            a.db.ks("cired:o/r", &marker);
            std::future::ready(head.clone())
        }).await);
        assert!(!clear_prepared_ci_markers_with(&a, "o/r", "local", &"b".repeat(40), || {
            a.db.kd("cired:o/r");
            a.db.ks("cired:o/r", &marker);
            std::future::ready(head.clone())
        }).await.unwrap());
        assert_eq!(a.db.kg("cired:o/r"), marker);
        a.db.run("delete from ci_hold_epochs where k='cired:o/r'", pa![]);
        assert!(red_with(&a, "o/r", "local", || std::future::ready(head.clone())).await);
        assert!(clear_prepared_ci_markers_with(&a, "o/r", "local", &"b".repeat(40), || {
            std::future::ready(head.clone())
        }).await.is_err());
        assert_eq!(a.db.kg("cired:o/r"), marker);
        a.db.ks("cired:o/r", &marker);
        assert!(!red_with(&a, "o/r", "local", || std::future::ready(head.clone())).await);
        assert!(clear_prepared_ci_markers_with(&a, "o/r", "local", &"b".repeat(40), || {
            std::future::ready(head.clone())
        }).await.unwrap());
        assert!(a.db.kg("cired:o/r").is_null());
    }

    #[test]
    fn ci_hold_snapshot_includes_global_and_host_markers_and_rejects_invalid_json() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        assert!(ci_markers(&a, "o/r", "@host").unwrap().is_empty());
        a.db.ks("cired:o/r", &json!({"sha":"a".repeat(40)}));
        a.db.ks("cired:o/r@host", &json!({"sha":"b".repeat(40)}));
        a.db.ks("cired:o/r@other", &json!({"sha":"c".repeat(40)}));
        let markers = ci_markers(&a, "o/r", "@host").unwrap();
        assert_eq!(markers.len(), 2);
        assert!(!markers.iter().all(|marker| ci_marker_superseded(
            &json!({"s":"b".repeat(40)}),
            marker
        )));
        assert_eq!(ci_markers(&a, "o/r", "").unwrap().len(), 1);
        a.db.run("update kv set v='{' where k='cired:o/r@host'", pa![]);
        assert!(ci_markers(&a, "o/r", "@host").is_err());
        a.db.run("drop table kv", pa![]);
        assert!(ci_markers(&a, "o/r", "").is_err());
    }

    #[test]
    fn ci_hold_cleanup_is_atomic_and_fail_closed() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let clear = |base: &str| {
            let expected = ci_marker_rows(&a.db.0.lock().unwrap(), "o/r", "@host")?;
            let generation = crate::gh::begin_head_observation(&a, "o/r");
            clear_superseded_ci_markers(&a, "o/r", "@host", base, &expected, Some(generation))
        };
        let base = "b".repeat(40);
        let old = json!({"sha":"a".repeat(40)});
        let current = json!({"sha":base});
        a.db.ks("cired:o/r", &old);
        a.db.ks("cired:o/r@host", &current);
        a.db.ks("cired:o/r@other", &old);
        assert!(!clear(&base).unwrap());
        assert_eq!(a.db.kg("cired:o/r"), old);
        assert_eq!(a.db.kg("cired:o/r@host"), current);
        a.db.ks("cired:o/r@host", &json!({"sha":"invalid"}));
        assert!(!clear(&base).unwrap());
        assert_eq!(a.db.kg("cired:o/r"), old);
        a.db.run("update kv set v='{' where k='cired:o/r@host'", pa![]);
        assert!(clear(&base).is_err());
        assert_eq!(a.db.kg("cired:o/r"), old);
        a.db.ks("cired:o/r@host", &old);
        assert!(!clear("invalid").unwrap());
        a.db.0.lock().unwrap().execute_batch(
            "create trigger fail_hold_delete before delete on kv
             when old.k='cired:o/r@host' begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(clear(&base).is_err());
        assert_eq!(a.db.kg("cired:o/r"), old);
        assert_eq!(a.db.kg("cired:o/r@host"), old);
        a.db.run("drop trigger fail_hold_delete", pa![]);
        assert!(clear(&base).unwrap());
        assert!(a.db.kg("cired:o/r").is_null());
        assert!(a.db.kg("cired:o/r@host").is_null());
        assert_eq!(a.db.kg("cired:o/r@other"), old);
        assert!(clear(&base).unwrap());
    }

    #[tokio::test]
    async fn prepared_ci_cleanup_requires_fresh_default_head_and_unchanged_holds() {
        for mutation in ["none", "stale_base", "invalid_head", "new_hold", "removed_hold", "newer_head", "pending_head"] {
            let a = std::sync::Arc::new(crate::app::App::new(
                crate::db::Db::mem(),
                std::env::temp_dir(),
                1,
                "x".into(),
            ));
            let base = "b".repeat(40);
            let old = json!({"sha":"a".repeat(40)});
            let newer = json!({"sha":"c".repeat(40)});
            a.db.ks("cired:o/r", &old);
            let cleared = clear_prepared_ci_markers_with(&a, "o/r", "local", &base, || {
                let head = match mutation {
                    "stale_base" => json!({"s":"c".repeat(40)}),
                    "invalid_head" => json!({"s":"invalid"}),
                    "new_hold" => {
                        a.db.ks("cired:o/r", &newer);
                        json!({"s":base})
                    }
                    "removed_hold" => {
                        a.db.kd("cired:o/r");
                        json!({"s":base})
                    }
                    "newer_head" => {
                        let newer = crate::gh::begin_head_observation(&a, "o/r");
                        assert!(crate::gh::publish_head_observation(
                            &a, "o/r", newer, &json!({"s":"c".repeat(40)})
                        ));
                        json!({"s":base})
                    }
                    "pending_head" => {
                        crate::gh::begin_head_observation(&a, "o/r");
                        json!({"s":base})
                    }
                    _ => json!({"s":base}),
                };
                std::future::ready(head)
            })
            .await
            .unwrap();
            assert_eq!(cleared, mutation == "none", "{mutation}");
            let expected = match mutation {
                "none" | "removed_hold" => Value::Null,
                "new_hold" => newer,
                _ => old,
            };
            assert_eq!(a.db.kg("cired:o/r"), expected);
        }
    }

    #[test]
    fn final_admission_requires_current_ci_proof_and_committed_history() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        a.db.run("insert into rp(full,on_,ci) values('o/r',1,'true')", pa![]);
        a.db.run(
            "insert into jobs(id,repo,kind,st) values(1,'o/r','fix','ready')",
            pa![],
        );
        let reserved = std::cell::Cell::new(0);
        let admit = || {
            record_ci_admission(&a, "o/r", "@host", 1, &[], || {
                reserved.set(reserved.get() + 1);
            })
        };
        let head = json!({"s":"b".repeat(40)});
        a.db.ks("cired:o/r", &json!({"sha":"a".repeat(40),"t":1}));
        let rows = ci_marker_rows(&a.db.0.lock().unwrap(), "o/r", "@host").unwrap();
        let generation = crate::gh::begin_head_observation(&a, "o/r");
        assert!(crate::gh::publish_ci_head_observation(&a, "o/r", generation, &head, &rows));
        // A hold written after pick must block final admission.
        a.db.ks("cired:o/r@host", &json!({"sha":"b".repeat(40),"t":2}));
        assert!(!admit().unwrap());
        assert_eq!(reserved.get(), 0);
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
        a.db.kd("cired:o/r@host");
        crate::gh::begin_head_observation(&a, "o/r");
        assert!(!admit().unwrap());
        let generation = crate::gh::begin_head_observation(&a, "o/r");
        assert!(crate::gh::publish_ci_head_observation(&a, "o/r", generation, &head, &rows));
        a.db.0.lock().unwrap().execute_batch(
            "create trigger fail_admit before insert on job_schedule
             begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(admit().is_err());
        assert_eq!(reserved.get(), 0);
        a.db.run("drop trigger fail_admit", pa![]);
        assert!(admit().unwrap());
        assert_eq!(reserved.get(), 1);
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 1);
        // Verified/pinned work preserves its existing exemption.
        a.db.ks("cired:o/r", &json!({"sha":"b".repeat(40)}));
        a.db.run("update jobs set st='submit' where id=1", pa![]);
        assert!(admit().unwrap());
        assert_eq!(reserved.get(), 2);
        a.db.run("update jobs set st='drop' where id=1", pa![]);
        assert!(admit().is_err());
        assert_eq!(reserved.get(), 2);
    }

    #[test]
    fn final_admission_rechecks_repository_policy_inside_transaction() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        a.db.run(
            "insert into rp(full,on_,ci,hunt) values('o/r',1,'true',1)",
            pa![],
        );
        a.db.run(
            "insert into jobs(id,repo,kind,st) values(1,'o/r','fix','ready'),(2,'o/r','hunt','ready')",
            pa![],
        );
        let reserved = std::cell::Cell::new(0);
        let admit = |id| {
            record_ci_admission(&a, "o/r", "", id, &[], || {
                reserved.set(reserved.get() + 1);
            })
        };
        for revoke in [
            "update rp set on_=0",
            "update rp set on_=null",
            "update rp set ci=null",
            "update rp set ci=' '",
            "update rp set ci=char(9)||char(10)",
        ] {
            a.db.run(revoke, pa![]);
            assert!(!admit(1).unwrap(), "{revoke}");
            assert!(!admit(2).unwrap(), "{revoke}");
            assert_eq!(reserved.get(), 0);
            assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
            a.db.run("update rp set on_=1,ci='true'", pa![]);
        }
        a.db.run("update rp set hunt=0", pa![]);
        assert!(!admit(2).unwrap());
        assert!(admit(1).unwrap());
        a.db.run("update rp set hunt=1", pa![]);
        assert!(admit(2).unwrap());
        a.db.run("update rp set on_=0,ci=''", pa![]);
        a.db.run("update jobs set st='submit' where id=1", pa![]);
        assert!(admit(1).unwrap());
        a.db.run("update jobs set d=json_object('rp',json('true')) where id=2", pa![]);
        assert!(!admit(2).unwrap());
        assert_eq!(reserved.get(), 3);
    }

    #[test]
    fn final_admission_rejects_pending_pr_operations_and_rolls_back_receipt() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci,on_) values('o/r','true',1)", pa![]);
        db.run(
            "insert into jobs(id,repo,kind,st,pr,d) values(1,'o/r','review','ready',1,'{}')",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db, std::env::temp_dir(), 1, "x".into(),
        ));
        let reserved = std::cell::Cell::new(0);
        let admit = || record_ci_admission(&a, "o/r", "", 1, &[], || {
            reserved.set(reserved.get() + 1);
        });
        let key = "steward:update:o/r#1";
        let pending = json!({
            "head":"a".repeat(40),"base":"b".repeat(40),"at":100,"status":"uncertain",
            "merge_activation":"a".repeat(32)
        });
        a.db.ks(key, &pending);
        assert!(!admit().unwrap());
        assert_eq!(a.db.kg(key), pending);
        a.db.ks(key, &json!({}));
        assert!(admit().is_err());
        a.db.run("delete from kv where k=?", pa![key.to_string()]);
        for key in ["steward:merge_attempt:o/r#1", "steward:merged:o/r#1"] {
            a.db.ks(key, &json!({}));
            assert!(!admit().unwrap());
            a.db.run("delete from kv where k=?", pa![key.to_string()]);
        }
        for fault in [
            "create trigger admission_fault after insert on job_schedule begin insert into kv(k,v) values('steward:merge_attempt:o/r#1','{}'); end;",
            "create trigger admission_fault after insert on job_schedule begin update jobs set pr=2 where id=new.job; end;",
        ] {
            a.db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(admit().is_err());
            assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
            assert_eq!(a.db.n("select pr from jobs where id=1", pa![]), 1);
            assert!(a.db.kg("steward:merge_attempt:o/r#1").is_null());
            a.db.run("drop trigger admission_fault", pa![]);
        }
        assert_eq!(reserved.get(), 0);
        assert!(admit().unwrap());
        assert_eq!(reserved.get(), 1);
    }

    #[test]
    fn final_admission_enforces_current_pr_caps_and_pending_lane_reservations() {
        let db=crate::db::Db::mem();
        db.run("insert into hs(id,ssh,ln,dk,on_) values('local','',1,0,1),('other','fixture-other',1,0,1)",pa![]);
        db.run("insert into rp(full,ci,on_,maxo,maxd) values('o/r','true',1,1,0),('o/other','true',1,1,0)",pa![]);
        let first=db.jnew("o/r",1,"fix","fixture","","ready","",json!({}),None,0.0);
        let second=db.jnew("o/r",2,"fix","fixture","","ready","",json!({}),None,0.0);
        let other=db.jnew("o/other",1,"fix","fixture","","ready","",json!({}),None,0.0);
        let a=std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        assert!(admit(&a,"o/r","local",first));
        // The first lane still has a ready job: no active-state count yet.
        assert_eq!(a.db.jg(first).unwrap().st,"ready");
        assert!(!admit(&a,"o/r","other",second));
        assert!(!a.lk.lock().unwrap().contains(&second));
        assert_eq!(a.db.n("select count(*) from job_schedule where job=? and admitted_at>0",pa![second]),0);
        assert!(admit(&a,"o/other","other",other));
        a.lk.lock().unwrap().remove(&other);
        a.act.lock().unwrap().remove("o/other other");
        a.lk.lock().unwrap().remove(&first);
        a.act.lock().unwrap().remove("o/r local");
        a.db.jset(first,&[("st",json!("done"))]);
        a.db.run("insert into prs(repo,num,st,t0) values('o/r',10,'merged',?)",pa![crate::db::day0()]);
        a.db.run("update rp set maxd=1 where full='o/r'",pa![]);
        assert!(!admit(&a,"o/r","other",second));
        a.db.run("update rp set maxd=0 where full='o/r'",pa![]);
        a.db.run("insert into prs(repo,num,st,t0) values('o/r',11,'open',0)",pa![]);
        assert!(!admit(&a,"o/r","other",second));
        a.db.run("update prs set st='closed' where repo='o/r' and num=11",pa![]);
        // A policy change inside the receipt write rolls back the admission.
        a.db.0.lock().unwrap().execute_batch(
            "create trigger quota_fault after insert on job_schedule
             begin update rp set maxo=2 where full='o/r'; end;",
        ).unwrap();
        assert!(!admit(&a,"o/r","other",second));
        assert_eq!(a.db.n("select maxo from rp where full='o/r'",pa![]),1);
        assert!(!a.lk.lock().unwrap().contains(&second));
        a.db.run("drop trigger quota_fault",pa![]);
        // Zero remains the explicit unlimited policy; negative and malformed
        // limits must not be interpreted as unlimited.
        for value in [
            rusqlite::types::Value::Integer(-1),
            rusqlite::types::Value::Text("invalid".into()),
        ] {
            a.db.run("update rp set maxo=? where full='o/r'",pa![value]);
            assert!(pick_quota_available(&a,"o/r").is_err());
            assert!(!admit(&a,"o/r","other",second));
        }
        a.db.run("update rp set maxo=1 where full='o/r'",pa![]);
        for raw in [r#"{"rs":false,"rs":true}"#,r#"{"rp":"true"}"#] {
            a.db.run("update jobs set d=? where id=?",pa![raw.to_string(),second]);
            assert!(!admit(&a,"o/r","other",second));
            assert!(!a.lk.lock().unwrap().contains(&second));
        }
        a.db.run("update jobs set d='{}' where id=?",pa![second]);
        assert!(pick_quota_available(&a,"o/r").unwrap());
        assert!(admit(&a,"o/r","other",second));
    }

    #[tokio::test]
    async fn disk_guard_rejects_unavailable_or_ambiguous_inventory_before_execution() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ssh,ln,dk,on_) values('fixture','',1,0,1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let host = crate::sh::try_ho(&a, "fixture").unwrap().unwrap();
        let ready = a.db.jnew(
            "o/ready", 1, "fix", "fixture", "", "ready", "", json!({"h":"fixture"}), None, 0.0,
        );
        a.db.jnew(
            "o/submit", 2, "fix", "fixture", "", "submit", "", json!({"h":"fixture"}), None, 0.0,
        );
        a.db.jnew(
            "o/approve", 3, "fix", "fixture", "", "approve", "", json!({"h":"fixture"}), None, 0.0,
        );
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Unresolvable assignments protect the checkout instead of disabling
        // the guard for every host.
        for raw in [
            r#"{"h":"fixture","h":"other"}"#,
            r#"{"h":42}"#,
            r#"{"h":"unknown-host"}"#,
            "[]",
            "{",
        ] {
            a.db.run(
                "update jobs set d=? where id=?",
                pa![raw.to_string(), ready],
            );
            let counter = calls.clone();
            let before = calls.load(std::sync::atomic::Ordering::SeqCst);
            let result = disk_with(&a, &host, move |_, _, script, _| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let protected = script.matches("-e 'o__ready/'").count() == 2;
                async move {
                    Out {
                        c: if protected { 0 } else { 9 },
                        o: String::new(),
                        e: String::new(),
                    }
                }
            })
            .await;
            assert_eq!(result.c, 0, "ambiguous assignment must be protected in both passes: {raw}");
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before + 1);
            assert!(a.cache_maintenance.lock().unwrap().is_empty());
        }
        // An active claim on a removed host is protected, not fatal.
        a.db.run("update jobs set d=? where id=?", pa![r#"{"h":"fixture"}"#, ready]);
        a.act.lock().unwrap().insert("o/gone gone-host".to_string());
        let counter = calls.clone();
        let result = disk_with(&a, &host, move |_, _, script, _| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let protected = script.matches("-e 'o__gone/'").count() == 2;
            async move { Out { c: if protected { 0 } else { 9 }, o: String::new(), e: String::new() } }
        })
        .await;
        assert_eq!(result.c, 0, "claim on unknown host must be protected");
        a.act.lock().unwrap().clear();
        // A pending row without a repository cannot name its checkout.
        a.db.run("update jobs set repo='' where id=?", pa![ready]);
        let before = calls.load(std::sync::atomic::Ordering::SeqCst);
        let counter = calls.clone();
        let result = disk_with(&a, &host, move |_, _, _, _| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Out { c: 0, o: String::new(), e: String::new() } }
        })
        .await;
        assert_eq!(result.c, -1);
        assert!(result.e.contains("disk guard protected inventory unavailable"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before);
        assert!(a.cache_maintenance.lock().unwrap().is_empty());
        a.db.run("update jobs set repo='o/ready' where id=?", pa![ready]);
        let baseline = calls.load(std::sync::atomic::Ordering::SeqCst);

        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table jobs rename to unavailable_jobs")
            .unwrap();
        let counter = calls.clone();
        let result = disk_with(&a, &host, move |_, _, _, _| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async {
                Out {
                    c: 0,
                    o: String::new(),
                    e: String::new(),
                }
            }
        })
        .await;
        assert_eq!(result.c, -1, "unavailable SQLite inventory must fail closed");
        assert!(result.e.contains("disk guard protected inventory unavailable"));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            baseline,
            "SQLite failure must not invoke the worker"
        );
        assert!(a.cache_maintenance.lock().unwrap().is_empty());
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table unavailable_jobs rename to jobs")
            .unwrap();
        a.db.run(
            "update jobs set d=? where id=?",
            pa![r#"{"h":"fixture"}"#, ready],
        );
        let counter = calls.clone();
        let recovered = disk_with(&a, &host, move |_, _, _, _| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async {
                Out {
                    c: 0,
                    o: String::new(),
                    e: String::new(),
                }
            }
        })
        .await;
        assert_eq!(recovered.c, 0);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), baseline + 1);
        assert!(a.cache_maintenance.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn disk_probe_reports_without_mutating() {
        let root = std::env::temp_dir().join(format!(
            "apollo-probe-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let _cleanup = TempDirGuard::new(root.clone());
        std::fs::create_dir_all(root.join("o__r/target")).unwrap();
        let run = |gb: &str| {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(disk_probe_script(root.to_str().unwrap(), gb))
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        // A negative quota can never be met: cleanup is needed.
        assert!(run("-1").starts_with("need\n"));
        assert!(root.join("o__r/target").is_dir(), "probe must not delete");
        let missing = std::process::Command::new("sh")
            .arg("-c")
            .arg(disk_probe_script(root.join("absent").to_str().unwrap(), 10))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(missing.stdout).unwrap(), "ok\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disk_guard_preserves_protected_checkouts_when_inventory_is_valid() {
        let root = std::env::temp_dir().join(format!(
            "apollo-disk-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let _cleanup = TempDirGuard::new(root.clone());
        let app_dir = root.join("app");
        let work = app_dir.join("work");
        std::fs::create_dir_all(&work).unwrap();

        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,ln,dk,on_) values('fixture','',1,0,1),('alias','',1,0,1),('other','other-host',1,0,1)",
            pa![],
        );
        db.run("insert into rp(full,ci,on_) values('o/ready','true',1)", pa![]);
        let ready = db.jnew(
            "o/ready", 1, "fix", "fixture", "", "ready", "", json!({"h":"fixture"}), None, 0.0,
        );
        db.jnew(
            "o/submit", 2, "fix", "fixture", "", "submit", "", json!({"h":"alias"}), None, 0.0,
        );
        db.jnew(
            "o/approve", 3, "fix", "fixture", "", "approve", "", json!({"h":"fixture"}), None, 0.0,
        );
        db.jnew(
            "o/other-host", 4, "fix", "fixture", "", "ready", "", json!({"h":"other"}), None, 0.0,
        );
        db.jnew(
            "o/unassigned", 5, "fix", "fixture", "", "ready", "", json!({}), None, 0.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            app_dir,
            1,
            "x".into(),
        ));
        a.act.lock().unwrap().insert("o/active alias".into());
        let host = crate::sh::try_ho(&a, "fixture").unwrap().unwrap();

        for repo in [
            "o__ready",
            "o__submit",
            "o__approve",
            "o__active",
            "o__other_host",
            "o__unassigned",
            "o__unprotected",
        ] {
            let target = work.join(repo).join("target");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(target.join("keep.txt"), "isolated fixture").unwrap();
        }

        let result = disk_with(&a, &host, move |app, _, script, _| async move {
            // Attempt real scheduler admission after the protected inventory
            // has been captured, before executing the actual cleanup script.
            assert!(!admit(&app, "o/ready", "fixture", ready));
            assert!(!app.lk.lock().unwrap().contains(&ready));
            let shell = format!(
                "df() {{ printf '%s\\n' 'Filesystem 1024-blocks Used Available Capacity Mounted on' 'fixture 100000000 99000000 1000 99% .'; }}\ndu() {{ printf '%s\\n' '100000000 .'; }}\n{script}"
            );
            let output = tokio::process::Command::new("bash")
                .arg("-c")
                .arg(shell)
                .output()
                .await
                .unwrap();
            Out {
                c: output.status.code().unwrap_or(-1),
                o: String::from_utf8_lossy(&output.stdout).into_owned(),
                e: String::from_utf8_lossy(&output.stderr).into_owned(),
            }
        })
        .await;

        assert_eq!(result.c, 0, "{}", result.e);
        assert!(a.cache_maintenance.lock().unwrap().is_empty());
        for repo in ["o__ready", "o__submit", "o__approve", "o__active"] {
            assert!(
                work.join(repo).join("target/keep.txt").is_file(),
                "protected checkout was modified: {repo}; output: {}",
                result.o
            );
        }
        assert!(
            !work.join("o__unprotected").exists(),
            "positive control was not reclaimed: {}",
            result.o
        );
        assert!(admit(&a, "o/ready", "fixture", ready));
        assert!(work.join("o__ready/target/keep.txt").is_file());
    }

    #[tokio::test]
    async fn disk_guard_serializes_target_admission_until_executor_finishes() {
        for mode in 0..3 {
            let db = crate::db::Db::mem();
            db.run(
                "insert into hs(id,ssh,ln,dk,on_) values('local','',2,0,1),('alias','',2,0,1),('other','fixture-other',2,0,1)",
                pa![],
            );
            db.run(
                "insert into rp(full,ci,on_,maxo,maxd) values('o/first','true',1,0,0),('o/other','true',1,0,0)",
                pa![],
            );
            let first = db.jnew(
                "o/first", 1, "fix", "fixture", "", "ready", "", json!({}), None, 0.0,
            );
            let other = db.jnew(
                "o/other", 2, "fix", "fixture", "", "ready", "", json!({}), None, 0.0,
            );
            let a = std::sync::Arc::new(crate::app::App::new(
                db,
                std::env::temp_dir(),
                1,
                "x".into(),
            ));
            let host = crate::sh::try_ho(&a, "local").unwrap().unwrap();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
            let app = a.clone();
            let expected_code = if mode == 1 { 7 } else { 0 };
            let caller = tokio::spawn(async move {
                disk_with(&app, &host, move |_, _, _, _| async move {
                    started_tx.send(()).unwrap();
                    finish_rx.await.unwrap();
                    Out {
                        c: expected_code,
                        o: String::new(),
                        e: String::new(),
                    }
                })
                .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
                .await
                .unwrap()
                .unwrap();

            // The real admission boundary must see the shared target lease,
            // including aliases. The independent physical target can proceed.
            assert!(!admit(&a, "o/first", "local", first));
            assert!(!admit(&a, "o/first", "alias", first));
            assert!(!a.lk.lock().unwrap().contains(&first));
            assert_eq!(
                a.db
                    .try_n("select count(*) from job_schedule where job=?", pa![first])
                    .unwrap(),
                0
            );
            assert!(admit(&a, "o/other", "other", other));
            let alias = crate::sh::try_ho(&a, "alias").unwrap().unwrap();
            let duplicate = disk_with(&a, &alias, |_, _, _, _| async {
                Out {
                    c: 0,
                    o: "unexpected executor invocation".into(),
                    e: String::new(),
                }
            })
            .await;
            assert_eq!(duplicate.c, -1);
            assert!(duplicate.e.contains("disk guard protected inventory unavailable"));

            if mode == 2 {
                caller.abort();
                assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
                // Cancellation of the caller is not completion of the
                // executor. Keep the claim until the latter actually stops.
                assert!(!admit(&a, "o/first", "alias", first));
                finish_tx.send(()).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while !a.cache_maintenance.lock().unwrap().is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            } else {
                finish_tx.send(()).unwrap();
                assert_eq!(caller.await.unwrap().c, expected_code);
            }
            assert!(a.cache_maintenance.lock().unwrap().is_empty());
            assert!(admit(&a, "o/first", "alias", first));
            assert!(a.lk.lock().unwrap().contains(&other));
            assert!(a.act.lock().unwrap().contains("o/other other"));
        }
    }

    #[tokio::test]
    async fn disk_guard_rejects_stale_configuration_and_failed_coordination() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ssh,ln,dk,on_) values('local','',1,0,1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let stale = crate::sh::try_ho(&a, "local").unwrap().unwrap();
        a.db.run("update hs set gb=51 where id='local'", pa![]);
        let result = disk_with(&a, &stale, |_, _, _, _| async {
            Out {
                c: 0,
                o: "unexpected executor invocation".into(),
                e: String::new(),
            }
        })
        .await;
        assert_eq!(result.c, -1);
        assert!(result.e.contains("disk guard protected inventory unavailable"));
        assert!(a.cache_maintenance.lock().unwrap().is_empty());
        let current = crate::sh::try_ho(&a, "local").unwrap().unwrap();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _reservation = a.cache_maintenance.lock().unwrap();
            panic!("fixture coordination failure");
        }));
        assert!(poisoned.is_err());
        let result = disk_with(&a, &current, |_, _, _, _| async {
            Out {
                c: 0,
                o: "unexpected executor invocation".into(),
                e: String::new(),
            }
        })
        .await;
        assert_eq!(result.c, -1);
        assert!(result.e.contains("disk guard protected inventory unavailable"));
    }

    #[tokio::test]
    async fn lane_releases_original_reservation_when_sqlite_fails_after_admission() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,ln,dk,on_) values('local','',1,0,1),('other','fixture-other',1,0,1)",
            pa![],
        );
        db.run(
            "insert into rp(full,ci,on_,maxo,maxd) values('o/first','true',1,0,0),('o/other','true',1,0,0)",
            pa![],
        );
        let first = db.jnew(
            "o/first", 1, "fix", "fixture", "", "ready", "", json!({}), None, 0.0,
        );
        let other = db.jnew(
            "o/other", 2, "fix", "fixture", "", "ready", "", json!({}), None, 0.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));

        assert!(admit(&a, "o/first", "local", first));
        assert!(admit(&a, "o/other", "other", other));
        assert!(a.lk.lock().unwrap().contains(&first));
        assert!(a.lk.lock().unwrap().contains(&other));
        assert!(a.act.lock().unwrap().contains("o/first local"));
        assert!(a.act.lock().unwrap().contains("o/other other"));

        let _other_lane =
            LaneReservationGuard::new(a.clone(), other, "o/other", "other", "other#1");
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table jobs rename to unavailable_jobs")
            .unwrap();
        assert!(a.db.observe_retry(first).is_err());

        run_lane_job(&a, first, "local", "o/first", "local#1").await;

        assert!(!a.lk.lock().unwrap().contains(&first));
        assert!(!a.act.lock().unwrap().contains("o/first local"));
        assert!(!a.lv.lock().unwrap().ln.contains_key(&first));
        assert!(a.lk.lock().unwrap().contains(&other));
        assert!(a.act.lock().unwrap().contains("o/other other"));
        assert_eq!(
            a.lv.lock().unwrap().ln.get(&other).map(String::as_str),
            Some("other#1"),
            "releasing one lane must preserve the other lane's reservation"
        );
    }

    #[test]
    fn scheduler_quota_and_hunter_rank_distinguish_missing_inventory() {
        let db=crate::db::Db::mem();
        db.run("insert into rp(full,ci,on_,maxo,maxd) values('o/r','true',1,1,1)",pa![]);
        let a=std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        assert!(pick_quota_available(&a,"o/r").unwrap());
        assert_eq!(hunter_rank_snapshot(&a,"o/r").unwrap(),(0,0.5));
        assert!(pick_quota_available(&a,"missing/r").is_err());
        a.db.run("insert into prs(repo,num,st,t0) values('o/r',1,'open',?)",pa![crate::db::day0()]);
        assert!(!pick_quota_available(&a,"o/r").unwrap());
        a.db.run("alter table prs rename to unavailable_prs",pa![]);
        assert!(pick_quota_available(&a,"o/r").is_err());
        assert!(hunter_rank_snapshot(&a,"o/r").is_err());
        a.db.run("alter table unavailable_prs rename to prs",pa![]);
        assert!(!pick_quota_available(&a,"o/r").unwrap());
        assert_eq!(hunter_rank_snapshot(&a,"o/r").unwrap(),(0,0.5));
    }

    #[tokio::test]
    async fn concurrent_pr_cap_admission_preserves_other_repository_progress() {
        let db=crate::db::Db::mem();
        db.run("insert into hs(id,ssh,ln,dk,on_) values('local','',1,0,1),('other','fixture-other',1,0,1)",pa![]);
        db.run("insert into rp(full,ci,on_,maxo,maxd) values('o/a','true',1,1,0),('o/b','true',1,1,0)",pa![]);
        let first=db.jnew("o/a",1,"fix","fixture","","ready","",json!({}),None,0.0);
        let second=db.jnew("o/a",2,"fix","fixture","","ready","",json!({}),None,0.0);
        let healthy=db.jnew("o/b",1,"fix","fixture","","ready","",json!({}),None,99.0);
        let a=std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        for id in [first,second] {
            a.db.set_job_schedule(id,Some(0),&[]).unwrap();
        }
        let barrier=std::sync::Barrier::new(2);
        let (left,right)=std::thread::scope(|scope| {
            let one=scope.spawn(|| {
                barrier.wait();
                admit(&a,"o/a","local",first)
            });
            let two=scope.spawn(|| {
                barrier.wait();
                admit(&a,"o/a","other",second)
            });
            (one.join().unwrap(),two.join().unwrap())
        });
        assert_ne!(left,right,"exactly one lane may claim the remaining PR capacity");
        let (winner,winner_host,loser,free_host)=if left {
            (first,"local",second,"other")
        } else {
            (second,"other",first,"local")
        };
        assert_eq!(a.db.jg(winner).unwrap().st,"ready");
        assert_eq!(a.db.jg(loser).unwrap().st,"ready");
        assert_eq!(a.db.n("select count(*) from job_schedule where admitted_at>0",pa![]),1);
        assert_eq!(a.db.n("select count(*) from job_schedule where job=? and admitted_at>0",pa![loser]),0);
        assert!(a.lk.lock().unwrap().contains(&winner));
        assert!(!a.lk.lock().unwrap().contains(&loser));

        // Even a manual P0 candidate on a saturated repo cannot monopolize
        // the picker. The independent repo may use the other lane.
        assert_eq!(pick(&a,free_host,false).await.map(|(id, _)| id),Some(healthy));
        assert!(!a.lk.lock().unwrap().contains(&loser));
        let release=|id:i64,repo:&str,host:&str| {
            assert!(a.lk.lock().unwrap().remove(&id));
            assert!(a.act.lock().unwrap().remove(&format!("{repo} {host}")));
            a.db.jset(id,&[("st",json!("done"))]);
        };
        release(healthy,"o/b",free_host);
        assert_eq!(pick(&a,free_host,false).await,None);

        // Completing work while publishing a PR still consumes the open cap.
        a.db.run("insert into prs(repo,num,st,t0) values('o/a',7,'open',?)",pa![crate::db::day0()]);
        release(winner,"o/a",winner_host);
        assert_eq!(pick(&a,free_host,false).await,None);
        // Closing frees the open cap but not today's published-PR count.
        a.db.run("update prs set st='merged' where repo='o/a' and num=7",pa![]);
        a.db.run("update rp set maxd=1 where full='o/a'",pa![]);
        assert_eq!(pick(&a,free_host,false).await,None);
        // Owner explicitly removes the daily cap. The previously denied
        // P0 job is still eligible and has never been admitted twice.
        a.db.run("update rp set maxd=0 where full='o/a'",pa![]);
        assert_eq!(pick(&a,free_host,false).await.map(|(id, _)| id),Some(loser));
        assert_eq!(a.db.n("select count(*) from job_schedule where admitted_at>0",pa![]),3);
        release(loser,"o/a",free_host);
        assert_eq!(pick(&a,free_host,false).await,None);
        assert!(a.lk.lock().unwrap().is_empty());
        assert!(a.act.lock().unwrap().is_empty());
    }

    #[test]
    fn final_admission_requires_durable_receipt_and_unchanged_decision() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(), std::env::temp_dir(), 1, "x".into(),
        ));
        a.db.run("insert into rp(full,ci) values('o/r','true')",pa![]);
        a.db.run("insert into jobs(id,repo,kind,st) values(1,'o/r','fix','ready')",pa![]);
        let reserved = std::cell::Cell::new(0);
        let admit = || record_ci_admission(&a,"o/r","",1, &[], || reserved.set(reserved.get()+1));
        a.db.ks("kill:1",&json!(true));
        assert!(!admit().unwrap());
        a.db.ks("kill:1",&json!("invalid"));
        assert!(admit().is_err());
        a.db.kd("kill:1");
        for fault in [
            "create trigger admission_fault before insert on job_schedule begin select raise(ignore); end;",
            "create trigger admission_fault after insert on job_schedule begin delete from job_schedule where job=new.job; end;",
            "create trigger admission_fault after insert on job_schedule begin update job_schedule set retry_after=1 where job=new.job; end;",
            "create trigger admission_fault after insert on job_schedule begin update jobs set st='drop' where id=new.job; end;",
            "create trigger admission_fault after insert on job_schedule begin update rp set on_=0; end;",
            "create trigger admission_fault after insert on job_schedule begin insert into kv(k,v) values('kill:1','true'); end;",
            "create trigger admission_fault after insert on job_schedule begin insert into kv(k,v) values('cired:o/r','{}'); end;",
        ] {
            a.db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(admit().is_err(),"{fault}");
            assert_eq!(reserved.get(),0);
            assert_eq!(a.db.n("select count(*) from job_schedule",pa![]),0);
            assert_eq!(a.db.jg(1).unwrap().st,"ready");
            assert_eq!(a.db.n("select on_ from rp where full='o/r'",pa![]),1);
            assert!(a.db.kg("kill:1").is_null());
            assert!(a.db.kg("cired:o/r").is_null());
            a.db.run("drop trigger admission_fault",pa![]);
        }
        assert!(admit().unwrap());
        assert_eq!(reserved.get(),1);
        assert_eq!(a.db.n("select count(*) from job_schedule",pa![]),1);
        // The same postcondition applies when refreshing an existing receipt.
        a.db.0.lock().unwrap().execute_batch(
            "create trigger admission_fault after update on job_schedule begin delete from job_schedule where job=new.job; end;",
        ).unwrap();
        assert!(admit().is_err());
        assert_eq!(reserved.get(),1);
        assert_eq!(a.db.n("select count(*) from job_schedule",pa![]),1);
    }

    #[test]
    fn concurrent_dependency_edits_and_admission_survive_reopen() {
        let path = std::env::temp_dir().join(format!("apollo-dependency-race-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        let db = crate::db::Db::open(&file).unwrap();
        db.run("insert into rp(full,on_,ci) values('o/r',1,'true')", pa![]);
        let first = db.jnew("o/r",1,"fix","first","","ready","",json!({}),None,0.0);
        let second = db.jnew("o/r",2,"fix","second","","ready","",json!({}),None,0.0);
        let left = crate::db::Db::open(&file).unwrap();
        let right = crate::db::Db::open(&file).unwrap();

        // Two independent connections, not merely one shared Rust mutex.
        left.0.lock().unwrap().busy_timeout(std::time::Duration::ZERO).unwrap();
        {
            let mut connection = db.0.lock().unwrap();
            let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            let error = left.set_job_schedule(first, Some(0), &[second]).unwrap_err();
            assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy));
            transaction.rollback().unwrap();
        }
        assert_eq!(db.n("select count(*) from job_dependencies",pa![]),0);
        assert_eq!(db.n("select count(*) from job_schedule",pa![]),0);
        left.0.lock().unwrap().busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (one,two) = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                left.set_job_schedule(first, Some(0), &[second])
            });
            let b = scope.spawn(|| {
                barrier.wait();
                right.set_job_schedule(second, Some(0), &[first])
            });
            (a.join().unwrap(),b.join().unwrap())
        });
        let (target, prerequisite) = match (one,two) {
            (Ok(()),Err(rusqlite::Error::InvalidQuery)) => (first,second),
            (Err(rusqlite::Error::InvalidQuery),Ok(())) => (second,first),
            other => panic!("expected one committed edit and one cycle rejection: {other:?}"),
        };
        std::mem::drop(left);
        std::mem::drop(right);
        std::mem::drop(db);

        {
            let db = crate::db::Db::open(&file).unwrap();
            assert_eq!(db.n("select count(*) from job_dependencies",pa![]),1);
            assert_eq!(db.n("select prerequisite from job_dependencies where job=?",pa![target]),prerequisite);
            assert_eq!(db.n("select count(*) from job_schedule",pa![]),1);
            let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
            let reserved = std::cell::Cell::new(0);
            let attempt = || record_ci_admission(&a,"o/r","",target, &[], ||reserved.set(reserved.get()+1));
            assert!(!a.db.schedule_eligible(target,"o/r",now()).unwrap());
            assert!(!matches!(attempt(),Ok(true)));
            a.db.jset(prerequisite,&[("st",json!("done")),("pr",json!(7))]);
            a.db.run("insert into prs(repo,num,st) values('other/r',7,'merged'),('o/r',7,'open')",pa![]);
            assert!(!matches!(attempt(),Ok(true)));
            a.db.run("update prs set st='merged' where repo='o/r' and num=7",pa![]);
            a.db.run("update job_schedule set retry_after=? where job=?",pa![now().saturating_add(3_600_000),target]);
            assert!(!matches!(attempt(),Ok(true)));
            assert_eq!(reserved.get(),0);
            a.db.run("update job_schedule set retry_after=0 where job=?",pa![target]);
            assert!(a.db.schedule_eligible(target,"o/r",now()).unwrap());
            // A later write inside admission invalidates the prerequisite.
            // The reservation callback must not run on this stale decision.
            a.db.run("create trigger dependency_revoked after update on job_schedule begin update prs set st='open' where repo='o/r' and num=7; end;",pa![]);
            assert!(attempt().is_err());
            assert_eq!(reserved.get(),0);
            assert_eq!(a.db.n("select count(*) from prs where repo='o/r' and num=7 and st='merged'",pa![]),1);
            assert_eq!(a.db.n("select admitted_at from job_schedule where job=?",pa![target]),0);
            a.db.run("drop trigger dependency_revoked",pa![]);
            assert!(attempt().unwrap());
            assert_eq!(reserved.get(),1);
            assert!(a.db.n("select admitted_at from job_schedule where job=?",pa![target])>0);
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn disk_full_admission_does_not_reserve_lane_or_persist_history() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci) values('o/r','true')", pa![]);
        db.run("insert into hs(id,ln,on_) values('local',2,1)", pa![]);
        let id = db.jnew("o/r", 1, "fix", "fixture", "", "ready", "", json!({}), None, 0.0);
        let a = std::sync::Arc::new(crate::app::App::new(
            db, std::env::temp_dir(), 1, "x".into(),
        ));
        {
            let c = a.db.0.lock().unwrap();
            c.execute_batch(
                "create table admission_pressure(payload blob);
                 create trigger admission_disk_full after insert on job_schedule
                 begin insert into admission_pressure values(zeroblob(1048576)); end;",
            ).unwrap();
            let pages: i64 = c.pragma_query_value(None, "page_count", |row| row.get(0)).unwrap();
            c.pragma_update(None, "max_page_count", pages).unwrap();
        }
        let error = record_ci_admission(&a, "o/r", "", id, &[], || panic!("reserved on failed write"))
            .unwrap_err();
        assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::DiskFull));
        assert!(!admit(&a, "o/r", "local", id));
        assert!(a.act.lock().unwrap().is_empty());
        assert!(a.lk.lock().unwrap().is_empty());
        assert_eq!(a.db.jg(id).unwrap().st, "ready");
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
        assert_eq!(a.db.n("select count(*) from admission_pressure", pa![]), 0);
        a.db.run("drop trigger admission_disk_full", pa![]);
        a.db.0.lock().unwrap().pragma_update(None, "max_page_count", 1_000_000).unwrap();
        assert!(admit(&a, "o/r", "local", id));
        assert!(a.act.lock().unwrap().contains("o/r local"));
        assert!(a.lk.lock().unwrap().contains(&id));
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 1);
    }

    #[test]
    fn busy_admission_rechecks_hold_committed_by_independent_writer() {
        let path = std::env::temp_dir().join(format!("apollo-admit-busy-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        {
            let db = crate::db::Db::open(&file).unwrap();
            db.run("insert into rp(full,ci) values('o/r','true')", pa![]);
            db.run("insert into hs(id,ln,on_) values('local',2,1)", pa![]);
            let id = db.jnew("o/r", 1, "fix", "fixture", "", "ready", "", json!({}), None, 0.0);
            db.0.lock().unwrap().busy_timeout(std::time::Duration::ZERO).unwrap();
            let a = std::sync::Arc::new(crate::app::App::new(
                db, path.clone(), 1, "x".into(),
            ));
            let mut other = rusqlite::Connection::open(&file).unwrap();
            let tx = other.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            tx.execute("insert into kv(k,v) values(?1,?2)", rusqlite::params![
                "cired:o/r", json!({"sha":"a".repeat(40),"t":1}).to_string()
            ]).unwrap();
            let error = record_ci_admission(&a, "o/r", "", id, &[], || panic!("reserved while busy"))
                .unwrap_err();
            assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy));
            assert!(!admit(&a, "o/r", "local", id));
            assert!(a.act.lock().unwrap().is_empty());
            assert!(a.lk.lock().unwrap().is_empty());
            tx.commit().unwrap();
            assert!(!admit(&a, "o/r", "local", id));
            assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
            assert!(a.act.lock().unwrap().is_empty());
            assert!(a.lk.lock().unwrap().is_empty());
            let suffix = hk(&a, "local");
            let rows = ci_marker_rows(&a.db.0.lock().unwrap(), "o/r", &suffix).unwrap();
            let generation = crate::gh::begin_head_observation(&a, "o/r");
            assert!(crate::gh::publish_ci_head_observation(
                &a, "o/r", generation, &json!({"s":"b".repeat(40)}), &rows
            ));
            assert!(admit(&a, "o/r", "local", id));
            assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 1);
            assert!(a.lk.lock().unwrap().contains(&id));
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn removed_repository_cannot_admit_stale_submission() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into jobs(id,repo,kind,st) values(1,'o/r','fix','submit')",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        assert!(!admit(&a, "o/r", "local", 1));
        assert!(a.lk.lock().unwrap().is_empty());
    }

    #[test]
    fn restartable_ci_rejects_unavailable_or_invalid_host_capacity() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ci,on_) values('fixture-ci',2,1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let host = "fixture-ci";
        assert!(try_slot(&a, host, true));
        assert_eq!(a.sem.lock().unwrap().get(host), Some(&1));
        a.db.run("update hs set ci='invalid' where id='fixture-ci'", pa![]);
        assert!(!try_slot(&a, host, true));
        assert_eq!(a.sem.lock().unwrap().get(host), Some(&1));
        a.db.run("update hs set ci=2,on_=0 where id='fixture-ci'", pa![]);
        assert!(!try_slot(&a, host, true));
        assert!(!try_slot(&a, "missing-host", true));
        a.db.run("alter table hs rename to fixture_hosts", pa![]);
        assert!(!try_slot(&a, host, true));
        assert_eq!(a.sem.lock().unwrap().get(host), Some(&1));
        unslot(&a, host);
        // Existing non-restartable work may still complete at the floor.
        assert!(try_slot(&a, host, false));
        unslot(&a, host);
        a.db.run("alter table fixture_hosts rename to hs", pa![]);
        a.db.run("update hs set on_=1 where id='fixture-ci'", pa![]);
        assert!(try_slot(&a, host, true));
        unslot(&a, host);
    }

    #[tokio::test]
    async fn legacy_ci_admission_defers_without_waiting_and_observes_cancellation() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ci,on_) values('fixture-ci',1,1)", pa![]);
        db.run("insert into rp(full,ci,on_) values('o/r','true',1)", pa![]);
        let id = db.jnew("o/r", 1, "fix", "fixture", "", "ci", "", json!({
            "h":"fixture-ci","br":"candidate","base":"a".repeat(40),"ap":true
        }), None, 0.0);
        let a = std::sync::Arc::new(crate::app::App::new(
            db, std::env::temp_dir(), 1, "x".into(),
        ));
        let mut j = a.db.jg(id).unwrap();
        assert!(try_slot(&a, &j.h(), true));
        assert!(matches!(ci(&a, &mut j).await, Err(X::Defer(reason)) if reason.contains("restartable checkpoint")));
        assert_eq!(a.sem.lock().unwrap().get(&j.h()), Some(&1));
        a.db.ks(&format!("kill:{id}"), &json!(true));
        assert!(matches!(ci(&a, &mut j).await, Err(X::Drop(_))));
        a.db.ks(&format!("kill:{id}"), &json!("invalid"));
        assert!(matches!(ci(&a, &mut j).await, Err(X::Defer(_))));
        a.db.ks(&format!("kill:{id}"), &json!(false));
        let wake = crate::app::SCHEDULE_WAKE.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        unslot(&a, &j.h());
        tokio::time::timeout(std::time::Duration::from_secs(3), wake).await.unwrap();
        assert!(try_slot(&a, &j.h(), true));
        unslot(&a, &j.h());
        assert_eq!(a.sem.lock().unwrap().get(&j.h()), Some(&0));
        let observed = a.db.observe_retry(id).unwrap();
        let mut retry = observed.job.clone();
        let delay = deferred_delay(&mut retry, false, false, false);
        a.db.defer_host_retry(&observed, &retry, now()+delay, "missing proof").unwrap();
        let saved = a.db.jg(id).unwrap();
        assert_eq!(saved.st, "ready");
        assert_eq!(saved.d["rs"], true);
        assert_eq!(saved.d["ap"], true);
        assert_eq!(saved.d["deferred_checkpoint"], "legacy_ci");
    }

    #[tokio::test]
    async fn stage_rejects_cancelled_or_unreadable_authorization_before_dispatch() {
        let db = crate::db::Db::mem();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let j = Job::of(json!({"id":42,"kind":"fix","d":{}}));
        let calls = std::cell::Cell::new(0);
        let work = || {
            calls.set(calls.get() + 1);
            std::future::ready(Ok(7))
        };
        a.db.ks("kill:42", &json!(true));
        assert!(matches!(stage(&a, &j, "fixer", work).await, Err(X::Drop(_))));
        a.db.ks("kill:42", &json!("invalid"));
        assert!(matches!(stage(&a, &j, "fixer", work).await, Err(X::Defer(_))));
        assert_eq!(calls.get(), 0);
        a.db.ks("kill:42", &json!(false));
        assert_eq!(stage(&a, &j, "fixer", work).await.unwrap(), 7);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn cancellation_state_is_strict_and_database_errors_defer_work() {
        let db = crate::db::Db::mem();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let j = Job::of(json!({"id":42,"kind":"fix","d":{}}));
        assert!(kill(&a, &j).is_ok());
        a.db.ks("kill:42", &json!(true));
        assert!(matches!(kill(&a, &j), Err(X::Drop(_))));
        a.db.ks("kill:42", &json!("invalid"));
        assert!(matches!(kill(&a, &j), Err(X::Defer(_))));
        a.db.run("drop table kv", pa![]);
        assert!(matches!(kill(&a, &j), Err(X::Defer(_))));
    }

    #[test]
    fn queued_cancellation_settles_only_unassigned_work_without_publication_intent() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into jobs(id,st,kind,d) values
             (1,'ready','fix','{}'),(2,'submit','fix','{\"ap\":true}'),
             (3,'ready','fix','{}'),(4,'submit','fix','{}'),
             (5,'ready','fix','{}'),(6,'ready','fix','{}')",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        for id in 1..=4 {
            a.db.ks(&format!("kill:{id}"), &json!(true));
        }
        a.db.ks("kill:5", &json!("invalid"));
        a.db.ks("kill:6", &json!(false));
        a.db.ks("submit_publication:4", &json!({"uncertain":true}));
        a.db.run(
            "insert into job_schedule(job,retry_after,retry_reason) values(1,12345,'offline')",
            pa![],
        );
        a.lk.lock().unwrap().insert(3);
        for fault in [
            "create trigger cancel_fault before update on jobs when new.id=2 begin select raise(ignore); end;",
            "create trigger cancel_fault after update on jobs when new.id=2 begin update jobs set d='{\"changed\":true}' where id=1; end;",
            "create trigger cancel_fault after update on jobs when new.id=2 begin insert into kv(k,v) values('submit_publication:1','{}'); end;",
        ] {
            a.db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(settle_queued_cancellations(&a).is_err());
            assert_eq!(a.db.jg(1).unwrap().st, "ready");
            assert_eq!(a.db.jg(1).unwrap().d, json!({}));
            assert_eq!(a.db.jg(2).unwrap().st, "submit");
            assert!(a.db.kg("submit_publication:1").is_null());
            a.db.run("drop trigger cancel_fault", pa![]);
        }
        assert_eq!(settle_queued_cancellations(&a).unwrap(), 2);
        assert_eq!(a.db.jg(1).unwrap().st, "drop");
        assert_eq!(a.db.jg(2).unwrap().st, "drop");
        assert_eq!(a.db.jg(2).unwrap().d["ap"], true);
        assert_eq!(a.db.n("select retry_after from job_schedule where job=1", pa![]), 12345);
        assert_eq!(a.db.jg(3).unwrap().st, "ready");
        assert_eq!(a.db.jg(4).unwrap().st, "submit");
        assert_eq!(a.db.kg("submit_publication:4"), json!({"uncertain":true}));
        assert_eq!(a.db.jg(5).unwrap().st, "ready");
        assert_eq!(a.db.jg(6).unwrap().st, "ready");
        a.lk.lock().unwrap().remove(&3);
        assert_eq!(settle_queued_cancellations(&a).unwrap(), 1);
        assert_eq!(a.db.jg(3).unwrap().st, "drop");
        assert_eq!(settle_queued_cancellations(&a).unwrap(), 0);
    }

    #[test]
    fn active_publication_failure_and_queued_cancellation_preserve_uncertain_effects() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        for (number, key) in [(1,"fork_intent"),(2,"fix_push_intent"),(3,"pr_receipt"),(4,"local_rewrite_intent")] {
            let id = a.db.jnew("o/r",number,"fix","fixture","","submit","",json!({"ap":true}),None,0.0);
            let worker = a.db.jg(id).unwrap();
            let mut current = worker.clone();
            if key == "pr_receipt" {
                a.db.ks(&submit_publication_key(&worker), &json!({}));
            } else {
                current.d[key] = json!({"uncertain":true});
                a.db.jd(&current);
            }
            a.db.ks(&format!("kill:{id}"), &json!(true));
            assert!(matches!(preserve_publication_failure(&a,&worker,X::Drop("dropped by the owner".into())),X::Defer(reason) if reason.contains("no replay")));
            let observed = a.db.observe_retry(id).unwrap();
            let mut retry = observed.job.clone();
            let delay = deferred_delay(&mut retry,true,false,false);
            a.db.defer_host_retry(&observed,&retry,now()+delay,"cancelled publication").unwrap();
            let saved = a.db.jg(id).unwrap();
            assert_eq!(saved.st,"submit");
            assert_eq!(saved.d["ap"],true);
            assert_eq!(settle_queued_cancellations(&a).unwrap(),0);
            assert_eq!(a.db.jg(id).unwrap().d,saved.d);
            recover(&a).unwrap();
            assert_eq!(a.db.jg(id).unwrap().d,saved.d);
        }
        let id = a.db.jnew("o/r",5,"fix","control","","submit","",json!({"ap":true}),None,0.0);
        let worker = a.db.jg(id).unwrap();
        assert!(matches!(preserve_publication_failure(&a,&worker,X::Drop("cancelled".into())),X::Drop(_)));
        a.db.ks(&format!("kill:{id}"), &json!(true));
        assert_eq!(settle_queued_cancellations(&a).unwrap(),1);
        assert_eq!(a.db.jg(id).unwrap().st,"drop");
    }

    #[test]
    fn worker_outcomes_require_exact_commit_and_protect_publication() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let id = a.db.jnew("o/r",1,"fix","fixture","","fix","",json!({"ap":true,"h":"local","ci_infra_attempts":1}),None,0.0);
        let observed = a.db.observe_retry(id).unwrap();
        let before = a.db.try_all("select * from jobs where id=?",pa![id]).unwrap();
        let mut next = observed.job.clone();
        next.d["failure"] = json!({"reason":"fixture"});
        for fault in [
            "create trigger fault before update on jobs begin select raise(ignore); end",
            "create trigger fault after update on jobs begin update jobs set why='wrong' where id=new.id; end",
            "create trigger fault after update on jobs begin insert into kv(k,v) values('submit_publication:'||new.id,'{}'); end",
        ] {
            a.db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(persist_worker_outcome(&a,&observed,&next,"drop","failed").is_err());
            assert!(persist_worker_outcome(&a,&observed,&observed.job,"ready","").is_err());
            assert_eq!(a.db.try_all("select * from jobs where id=?",pa![id]).unwrap(),before);
            assert_eq!(a.db.try_n("select count(*) from kv where k=?",pa![submit_publication_key(&next)]).unwrap(),0);
            a.db.0.lock().unwrap().execute_batch("drop trigger fault").unwrap();
        }
        let key = submit_publication_key(&next);
        a.db.ks(&key,&json!({}));
        assert!(persist_worker_outcome(&a,&observed,&next,"drop","failed").is_err());
        a.db.kd(&key);
        let mut wrong = next.clone();
        wrong.d["ap"] = json!(false);
        assert!(persist_worker_outcome(&a,&observed,&wrong,"drop","failed").is_err());
        persist_worker_outcome(&a,&observed,&observed.job,"ready","").unwrap();
        assert_eq!(a.db.jg(id).unwrap().st,"ready");
        assert!(persist_worker_outcome(&a,&observed,&next,"drop","stale").is_err());
        let current = a.db.observe_retry(id).unwrap();
        persist_worker_outcome(&a,&current,&next,"drop","failed").unwrap();
        let saved = a.db.jg(id).unwrap();
        assert_eq!(saved.st,"drop");
        assert_eq!(saved.why,"failed");
        assert_eq!(saved.d["ap"],true);
        assert_eq!(saved.d["ci_infra_attempts"],1);
        assert!(persist_worker_outcome(&a,&current,&next,"drop","replay").is_err());
    }

    #[test]
    fn approval_publication_preserves_cancellation_and_complete_preview() {
        let db = crate::db::Db::mem();
        // Exercise the production job constructor: repo, num and t0 must
        // survive the identity check, rather than relying on NULL defaults.
        db.run("insert into rp(full) values('o/r')",pa![]);
        assert_eq!(db.jnew("o/r",12,"fix","Fixture","","ready","",json!({}),None,0.0),1);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let j = a.db.jg(1).unwrap();
        let mut next = j.d.clone();
        next["pt"] = json!("complete preview");
        a.db.ks("kill:1", &json!(true));
        assert!(matches!(publish_approval(&a,&j,&next,"waiting"), Err(X::Drop(_))));
        assert_eq!(a.db.jg(1).unwrap().st, "ready");
        a.db.kd("kill:1");
        let before = a.db.try_all("select * from jobs where id=1",pa![]).unwrap();
        for fault in [
            "create trigger fault before update on jobs when new.st='approve' begin select raise(ignore); end",
            "create trigger fault after update on jobs when new.st='approve' begin update jobs set d=old.d where id=new.id; end",
            "create trigger fault after update on jobs when new.st='approve' begin update jobs set why='wrong' where id=new.id; end",
            "create trigger fault after update on jobs when new.st='approve' begin insert into kv(k,v) values('kill:1','true'); end",
            "create trigger fault after update on jobs when new.st='approve' begin insert into kv(k,v) values('submit_publication:1','{}'); end",
        ] {
            a.db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(matches!(publish_approval(&a,&j,&next,"waiting"),Err(X::Defer(_))),"{fault}");
            assert_eq!(a.db.try_all("select * from jobs where id=1",pa![]).unwrap(),before);
            assert!(a.db.kg("kill:1").is_null());
            assert!(a.db.kg("submit_publication:1").is_null());
            a.db.run("drop trigger fault",pa![]);
        }
        a.db.ks("submit_publication:1",&json!({}));
        assert!(publish_approval(&a,&j,&next,"waiting").is_err());
        a.db.kd("submit_publication:1");
        a.db.run("update jobs set d=json_set(d,'$.ap',json('true')) where id=1",pa![]);
        assert!(publish_approval(&a,&j,&next,"waiting").is_err());
        assert_eq!(a.db.jg(1).unwrap().d["ap"],true);
        a.db.run("update jobs set d=json_set(d,'$.ap',json('false'),'$.newer',1) where id=1",pa![]);
        assert!(publish_approval(&a,&j,&next,"waiting").is_err());
        assert_eq!(a.db.jg(1).unwrap().d["newer"],1);
        a.db.run("update jobs set d='{}' where id=1",pa![]);
        let mut invalid = next.clone();
        invalid["ci_infra_attempts"] = json!(0);
        assert!(publish_approval(&a,&j,&invalid,"waiting").is_err());
        assert!(publish_approval(&a,&j,&next,"waiting").is_ok());
        assert_eq!(a.db.jg(1).unwrap().st, "approve");
        assert_eq!(a.db.jg(1).unwrap().d["pt"], "complete preview");
        assert!(publish_approval(&a,&j,&next,"repeated").is_err());
        assert_eq!(a.db.jg(1).unwrap().why,"waiting");
    }

    #[test]
    fn approval_preview_rejects_incomplete_or_changed_job_identity() {
        let db = crate::db::Db::mem();
        db.run("insert into jobs(id,st,kind) values(1,'ready','fix')",pa![]);
        let j = db.jg(1).unwrap();
        let mut next = j.d.clone();
        next["pt"] = json!("complete preview");
        let before = db.try_all("select * from jobs where id=1",pa![]).unwrap();
        assert!(persist_approval_preview(&db,&j,&next,"waiting").is_err());
        assert_eq!(db.try_all("select * from jobs where id=1",pa![]).unwrap(),before);
        db.run("insert into rp(full) values('o/r')",pa![]);
        let id = db.jnew("o/r",12,"fix","Fixture","","ready","",json!({}),None,0.0);
        let j = db.jg(id).unwrap();
        let mut next = j.d.clone();
        next["pt"] = json!("complete preview");
        for (sql,restore) in [
            ("update jobs set repo='other/r' where id=2","update jobs set repo='o/r' where id=2"),
            ("update jobs set num=13 where id=2","update jobs set num=12 where id=2"),
            ("update jobs set t0=t0+1 where id=2","update jobs set t0=t0-1 where id=2"),
        ] {
            db.run(sql,pa![]);
            let before = db.try_all("select * from jobs where id=2",pa![]).unwrap();
            assert!(persist_approval_preview(&db,&j,&next,"waiting").is_err(),"{sql}");
            assert_eq!(db.try_all("select * from jobs where id=2",pa![]).unwrap(),before);
            db.run(restore,pa![]);
        }
        persist_approval_preview(&db,&j,&next,"waiting").unwrap();
        assert_eq!(db.jg(id).unwrap().d["pt"],"complete preview");
    }

    #[test]
    fn startup_recovery_rejects_partially_released_analysis_tickets() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute_batch(
            "insert into rp(full) values('o/r');
             insert into prs(repo,num,st) values('o/r',1,'open'),('o/r',2,'open');
             insert into watcher_retry(repo,num,head,snapshot,attempts,next_attempt_at,analysis_ticket)
             values('o/r',1,'head','t',2,600000,'one'),('o/r',2,'head','t',3,1800000,'two');
             insert into jobs(id,st,kind,d) values(1,'fix','fix','{}');
             create trigger ignore_release before update on watcher_retry
             when old.num=2 and new.analysis_ticket is null
             begin select raise(ignore); end;",
        ).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let before = a.db.try_all("select * from watcher_retry order by num", vec![]).unwrap();
        assert!(recover(&a).is_err());
        assert_eq!(a.db.try_all("select * from watcher_retry order by num", vec![]).unwrap(), before);
        assert_eq!(a.db.jg(1).unwrap().st, "fix");
        a.db.0.lock().unwrap().execute_batch("drop trigger ignore_release").unwrap();
        recover(&a).unwrap();
        let after = a.db.try_all("select * from watcher_retry order by num", vec![]).unwrap();
        let mut expected = before;
        for row in &mut expected {
            row["analysis_ticket"] = Value::Null;
        }
        assert_eq!(after, expected);
        assert_eq!(a.db.jg(1).unwrap().st, "ready");
        recover(&a).unwrap();
        assert_eq!(a.db.try_all("select * from watcher_retry order by num", vec![]).unwrap(), after);
    }

    #[test]
    fn startup_recovery_is_atomic_and_preserves_approved_submission() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute_batch(
            "insert into jobs(id,st,kind,d) values
             (1,'fix','fix','{\"h\":\"local\"}'),
             (2,'ci','fix','{\"h\":\"local\",\"br\":\"fix/2\"}'),
             (3,'submit','fix','{\"ap\":true,\"h\":\"local\",\"br\":\"fix/3\"}'),
             (4,'done','fix','{}');
             create trigger fail_recovery before update on jobs when old.id=2 begin select raise(abort,'injected'); end;",
        ).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        assert!(recover(&a).is_err());
        assert_eq!(a.db.jg(1).unwrap().st, "fix");
        assert_eq!(a.db.jg(2).unwrap().st, "ci");
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger fail_recovery")
            .unwrap();
        a.db.run("update jobs set d='invalid' where id=2", pa![]);
        assert!(recover(&a).is_err());
        assert_eq!(a.db.jg(1).unwrap().st, "fix");
        a.db.run(
            "update jobs set d=? where id=2",
            pa![json!({"h":"local","br":"fix/2"}).to_string()],
        );
        recover(&a).unwrap();
        let prep = a.db.jg(1).unwrap();
        let verified = a.db.jg(2).unwrap();
        assert_eq!(prep.st, "ready");
        assert_eq!(prep.d["rp"], true);
        assert_eq!(verified.st, "ready");
        assert_eq!(verified.d["rs"], true);
        assert_eq!(a.db.jg(3).unwrap().st, "submit");
        assert_eq!(a.db.jg(3).unwrap().d["ap"], true);
        assert_eq!(a.db.jg(4).unwrap().st, "done");
        recover(&a).unwrap();
        assert_eq!(a.db.jg(1).unwrap().d, prep.d);
        assert_eq!(a.db.jg(2).unwrap().d, verified.d);
    }

    #[test]
    fn startup_recovery_rejects_duplicate_job_evidence_without_releasing_receipts() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute_batch(
            "insert into rp(full,bud) values('o/r',0);
             insert into prs(repo,num,st) values('o/r',1,'open');
             insert into watcher_retry(repo,num,head,snapshot,attempts,next_attempt_at,analysis_ticket)
             values('o/r',1,'head','t',2,600000,'pending-ticket');
             insert into jobs(id,repo,st,kind,d) values
             (1,'o/r','fix','fix','{}'),
             (2,'o/r','submit','fix','{}');",
        ).unwrap();
        db.ks("set", &json!({"tokday":0,"budday":0}));
        let receipt = db.reserve_provider_usage(
            None, String::new(), "hunter".into(), "codex:".into(), true,
        ).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(
            db, std::env::temp_dir(), 1, "x".into(),
        ));
        let retry = a.db.try_all("select * from watcher_retry", vec![]).unwrap();
        let costs = a.db.try_all("select * from cost", vec![]).unwrap();
        for raw in [
            r#"{"ap":false,"ap":true}"#,
            r#"{"ap":true,"ap":false}"#,
            r#"{"ap":false,"\u0061p":true}"#,
            r#"{"opt":true,"opt":false}"#,
            r#"{"opt":false,"opt":true}"#,
            r#"{"ci_infra_attempts":2,"ci_infra_attempts":0}"#,
            r#"{"proof":{"ok":false,"ok":true}}"#,
        ] {
            a.db.run("update jobs set d=? where id=2", pa![raw.to_string()]);
            let before = a.db.try_all("select * from jobs order by id", vec![]).unwrap();
            assert!(recover(&a).is_err(), "{raw}");
            assert_eq!(a.db.try_all("select * from jobs order by id", vec![]).unwrap(), before);
            assert_eq!(a.db.try_all("select * from watcher_retry", vec![]).unwrap(), retry);
            assert_eq!(a.db.try_all("select * from cost", vec![]).unwrap(), costs);
            assert!(a.db.codex_background_pending().unwrap());
        }
        a.db.run(
            "update jobs set d=? where id=2",
            pa![json!({"ap":true,"h":"local","br":"fix/2"}).to_string()],
        );
        recover(&a).unwrap();
        assert_eq!(a.db.jg(1).unwrap().st, "ready");
        assert_eq!(a.db.jg(2).unwrap().st, "submit");
        assert_eq!(a.db.jg(2).unwrap().d["ap"], true);
        let mut expected = retry;
        expected[0]["analysis_ticket"] = Value::Null;
        assert_eq!(a.db.try_all("select * from watcher_retry", vec![]).unwrap(), expected);
        assert_eq!(a.db.try_all("select * from cost", vec![]).unwrap(), costs);
        assert!(a.db.codex_background_pending().unwrap());
        recover(&a).unwrap();
        assert_eq!(a.db.try_all("select * from cost", vec![]).unwrap(), costs);
        a.db.finish_provider_usage(&receipt, [0; 4], None, true).unwrap();
        assert!(!a.db.codex_background_pending().unwrap());
    }

    #[test]
    fn startup_recovery_rolls_back_mutated_ci_debt_or_preserved_submission() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute_batch(
            "insert into jobs(id,repo,st,kind,pr,d) values
             (1,'o/r','ci','fix',7,'{\"h\":\"local\",\"br\":\"fix/1\",\"ci_infra_attempts\":2}'),
             (2,'o/r','fix','fix',null,'{\"h\":\"local\"}'),
             (3,'o/r','submit','fix',null,'{\"ap\":true,\"h\":\"local\",\"br\":\"fix/3\"}');
             insert into ci_pr_budget(repo,number,job,charged) values('o/r',7,1,2);",
        ).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,std::env::temp_dir(),1,"x".into(),
        ));
        let before = a.db.try_all("select * from jobs order by id",vec![]).unwrap();
        for fault in [
            "create trigger recovery_fault after update on jobs when new.id=1 begin update jobs set d=json_remove(d,'$.ci_infra_attempts') where id=1; end;",
            "create trigger recovery_fault after update on jobs when new.id=2 begin update jobs set d=json_remove(d,'$.ci_infra_attempts') where id=1; end;",
            "create trigger recovery_fault after update on jobs when new.id=2 begin update jobs set d=json_remove(d,'$.ap') where id=3; end;",
            "create trigger recovery_fault after update on jobs when new.id=2 begin update jobs set prio=0 where id=1; end;",
        ] {
            a.db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(recover(&a).is_err());
            assert_eq!(a.db.try_all("select * from jobs order by id",vec![]).unwrap(),before);
            a.db.run("drop trigger recovery_fault",pa![]);
        }
        recover(&a).unwrap();
        let job = a.db.jg(1).unwrap();
        assert_eq!(job.st,"ready");
        assert_eq!(job.d["rs"],true);
        assert_eq!(ci_budget_count(&job.d),Some(2));
        assert_eq!(pr_ci_debt(&a.db.0.lock().unwrap(),&job).unwrap(),(2,2));
        assert_eq!(a.db.jg(3).unwrap().st,"submit");
        assert_eq!(a.db.jg(3).unwrap().d["ap"],true);
        recover(&a).unwrap();
        assert_eq!(a.db.jg(1).unwrap().d,job.d);
    }

    #[test]
    fn staged_acceptance_rolls_back_both_writes_and_preserves_checkpoints() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let original = json!({"base":"a".repeat(40),"br":"fix/1","staged_red":{"test_commit":"b".repeat(40)},"staged_green":{"commit":"c".repeat(40)},"red_output":"failed assertion output","proof":{"test_commit":"b".repeat(40),"fix_commit":"c".repeat(40),"b_exit":0},"last_review":{"verdict":{"ok":true}}});
        let id = db.jnew("o/r",1,"fix","fixture","","review","",original.clone(),None,0.0);
        let mut job = db.jg(id).unwrap();
        let started = now()-1;
        let attempt = db.run("insert into fix_attempts(job,attempt,model,started) values(?,1,'codex:',?)",pa![id,started]);
        assert!(attempt > 0);
        let f = json!({"title":"accepted candidate"});
        for fault in [
            "create trigger fault before update on jobs begin select raise(ignore); end",
            "create trigger fault before update on fix_attempts begin select raise(ignore); end",
            "create trigger fault after update on jobs begin update fix_attempts set outcome='running' where job=new.id; end",
            "create trigger fault after update on jobs begin update rp set on_=0 where full='o/r'; end",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(finish_fix_acceptance_tx(&db,&mut job,&f,true,Some((attempt,started))).is_err());
            assert_eq!(job.d,original);
            assert_eq!(db.jg(id).unwrap().d,original);
            assert_eq!(db.n("select count(*) from fix_attempts where id=? and finished is null and outcome='running'",pa![attempt]),1);
            assert_eq!(db.n("select on_ from rp where full='o/r'",pa![]),1);
            db.run("drop trigger fault",pa![]);
        }
        assert!(finish_fix_acceptance_tx(&db,&mut job,&f,true,Some((attempt,started+1))).is_err());
        assert!(finish_fix_acceptance_tx(&db,&mut job,&f,true,Some((attempt+1,started))).is_err());
        assert_eq!(job.d,original);
        db.ks(&format!("kill:{id}"),&json!(true));
        assert!(finish_fix_acceptance_tx(&db,&mut job,&f,true,Some((attempt,started))).is_err());
        db.kd(&format!("kill:{id}"));
        finish_fix_acceptance_tx(&db,&mut job,&f,true,Some((attempt,started))).unwrap();
        assert_eq!(db.jg(id).unwrap().d,job.d);
        assert_eq!(job.d["f"],f);
        assert!(job.d["staged_red"].is_null() && job.d["staged_green"].is_null());
        assert!(job.d["red_output"].is_null());
        assert!(!has_staged_checkpoint(&job));
        assert_eq!(db.n("select count(*) from fix_attempts where id=? and finished is not null and outcome='accepted'",pa![attempt]),1);
        assert!(finish_fix_acceptance_tx(&db,&mut job,&f,true,Some((attempt,started))).is_err());
    }

    #[test]
    fn red_precommit_requires_exact_persistence_and_current_authorization() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let original = json!({"base":"a".repeat(40),"br":"fix/1","unrelated":1});
        let id = db.jnew("o/r",1,"fix","fixture","","fix","",original.clone(),None,0.0);
        let mut j = db.jg(id).unwrap();
        let marker = json!({"test_cmd":"test","tests":["failure"],"stage":"pending"});
        for fault in [
            "create trigger fault before update on jobs begin select raise(ignore); end",
            "create trigger fault after update on jobs begin update jobs set d=old.d where id=new.id; end",
            "create trigger fault after update on jobs begin update rp set on_=0 where full='o/r'; end",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(persist_red_precommit(&db,&mut j,"staged_red",marker.clone()).is_err());
            assert_eq!(j.d,original);
            assert_eq!(db.jg(id).unwrap().d,original);
            assert_eq!(db.n("select on_ from rp where full='o/r'",pa![]),1);
            db.run("drop trigger fault",pa![]);
        }
        db.run("update jobs set d=json_set(d,'$.unrelated',2) where id=?",pa![id]);
        persist_red_precommit(&db,&mut j,"staged_red",marker.clone()).unwrap();
        assert_eq!(j.d["unrelated"],2);
        assert_eq!(db.jg(id).unwrap().d,j.d);
        db.ks(&format!("kill:{id}"),&json!(true));
        assert!(persist_red_precommit(&db,&mut j,"red_output",json!("failure")).is_err());
        db.kd(&format!("kill:{id}"));
        let mut stale = j.clone();
        db.run("update jobs set d=json_set(d,'$.staged_red.stage','committed') where id=?",pa![id]);
        assert!(persist_red_precommit(&db,&mut stale,"red_output",json!("failure")).is_err());
        assert_eq!(db.jg(id).unwrap().d["staged_red"]["stage"],"committed");
        db.run("update jobs set d=json_set(d,'$.staged_red.stage','pending') where id=?",pa![id]);
        persist_red_precommit(&db,&mut j,"red_output",json!("failure")).unwrap();
        assert_eq!(db.jg(id).unwrap().d,j.d);
        assert_eq!(j.d["red_output"],"failure");
    }

    #[test]
    fn approved_lessons_reach_production_prompts_after_database_reopen() {
        let path = std::env::temp_dir().join(format!("apollo-lesson-prompt-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        let job_id;
        let key;
        let note = "Preserve the unique regression sentinel 52913";
        {
            let db = crate::db::Db::open(&file).unwrap();
            let a = std::sync::Arc::new(crate::app::App::new(db, path.clone(), 1, "x".into()));
            a.db.ks("set", &json!({"supervised_lessons":true}));
            job_id = a.db.jnew("o/r",1,"fix","fixture","","done","",
                json!({"proof":{"fix_commit":"a".repeat(40)}}),None,0.0);
            let j = a.db.jg(job_id).unwrap();
            crate::routing::lesson(&a, job_id, "codex:", &json!({"ok":false}), "evidence", "diff");
            let rows = crate::routing::lessons(&a).unwrap();
            key = rows[0]["key"].as_str().unwrap().to_string();
            assert!(!fixp(&a, &j, "", &crate::routing::approved_context(&a, &j.repo)).contains(note));
            crate::routing::review_lesson(&a, &key, "approve", note, 7).unwrap();
        }
        {
            let db = crate::db::Db::open(&file).unwrap();
            let a = std::sync::Arc::new(crate::app::App::new(db, path.clone(), 1, "x".into()));
            let j = a.db.jg(job_id).unwrap();
            let prompt = fixp(&a, &j, "", &crate::routing::approved_context(&a, &j.repo));
            assert!(prompt.contains(note));
            assert!(prompt.contains("never override verification, CI, security or independent review"));
            assert!(staged_prompt(&a, &j, "", true, "").contains(note));
            let mut foreign = j.clone();
            foreign.repo = "other/r".into();
            assert!(!fixp(&a, &foreign, "", &crate::routing::approved_context(&a, &foreign.repo)).contains(note));
            crate::routing::review_lesson(&a, &key, "revoke", "", 7).unwrap();
        }
        {
            let db = crate::db::Db::open(&file).unwrap();
            let a = std::sync::Arc::new(crate::app::App::new(db, path.clone(), 1, "x".into()));
            let j = a.db.jg(job_id).unwrap();
            assert!(!fixp(&a, &j, "", &crate::routing::approved_context(&a, &j.repo)).contains(note));
            assert!(!staged_prompt(&a, &j, "", true, "").contains(note));
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn coderabbit_review_prompt_never_claims_maintainer_authority() {
        let mut job = Job::of(json!({"kind":"review","d":{"coderabbit_source":"coderabbit"}}));
        let (authority, action) = review_prompt_policy(&job);
        assert!(authority.contains("untrusted advisory findings"));
        assert!(action.contains("Independently verify"));
        assert!(!authority.contains("A maintainer requested"));
        job.d = json!({"steward_review_id":"coderabbit"});
        assert_eq!(review_prompt_policy(&job), (authority, action));
        job.d = json!({"steward_review_id":42});
        assert_eq!(review_prompt_policy(&job).0, "A maintainer requested a change:");
    }

    #[test]
    fn automated_review_authorization_is_bound_to_current_policy_and_finding_epoch() {
        let db = crate::db::Db::mem();
        let head = "a".repeat(40);
        db.run(
            "insert into rp(full,on_,coderabbit_repair,coderabbit_epoch,steward_repair) values('o/r',1,1,4,1)",
            vec![],
        );
        db.run(
            "insert into prs(repo,num,st) values('o/r',1,'open')",
            vec![],
        );
        let mut job = Job::of(json!({"id":7,"repo":"o/r","pr":1,"kind":"review","d":{
            "steward_head":head,"coderabbit_source":"coderabbit","coderabbit_comment_ids":[91]
        }}));
        assert!(automated_review_authorized(&db, &job).is_err());
        db.run(
            "insert into coderabbit_findings(repo,number,comment_id,review_id,head,state,severity,body_hash,activation,job,created_at,updated_at) values('o/r',1,91,5,?,'queued','high','hash',4,7,0,0)",
            pa![head.clone()],
        );
        assert!(automated_review_authorized(&db, &job).is_ok());
        job.d["coderabbit_comment_ids"] = json!([91,91]);
        assert!(automated_review_authorized(&db, &job).is_err());
        job.d["coderabbit_comment_ids"] = json!([91,92]);
        assert!(automated_review_authorized(&db, &job).is_err());
        job.d["coderabbit_comment_ids"] = json!([91]);
        db.run("update rp set coderabbit_repair=0,coderabbit_epoch=5", vec![]);
        assert!(automated_review_authorized(&db, &job).is_err());
        db.run("update rp set coderabbit_repair=1,coderabbit_epoch=6", vec![]);
        assert!(automated_review_authorized(&db, &job).is_err());
        job.d = json!({"steward_head":head,"steward_review_id":91});
        assert!(automated_review_authorized(&db, &job).is_err());
        let policy = db.one("select steward_activation from rp", vec![]).unwrap();
        job.d["steward_activation"] = policy["steward_activation"].clone();
        assert!(automated_review_authorized(&db, &job).is_ok());
        db.run("update rp set steward_repair=0", vec![]);
        assert!(automated_review_authorized(&db, &job).is_err());
        db.run("update rp set steward_repair=1", vec![]);
        assert!(automated_review_authorized(&db, &job).is_err());
        job.d["steward_activation"] =
            db.one("select steward_activation from rp", vec![]).unwrap()["steward_activation"].clone();
        assert!(automated_review_authorized(&db, &job).is_ok());
        db.run("delete from rp", vec![]);
        db.run("insert into rp(full,on_,steward_repair) values('o/r',1,1)", vec![]);
        assert!(automated_review_authorized(&db, &job).is_err());
        job.d = json!({});
        assert!(automated_review_authorized(&db, &job).is_ok());
    }

    #[test]
    fn new_human_review_requires_current_base_before_work_and_push() {
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let mut job = Job::of(json!({"kind":"review","repo":"o/r","pr":7,"d":{
            "steward_review_id":91,"source_head":head,"steward_head":head,
            "head":"o/r","branch":"fix","steward_base_ref":"main","steward_base_sha":base
        }}));
        let remote = json!({"number":7,"state":"open","draft":false,
            "head":{"sha":head,"ref":"fix","repo":{"full_name":"o/r"}},
            "base":{"sha":base,"ref":"main","repo":{"full_name":"o/r"}}});
        assert!(check_human_review_snapshot(&job, &remote).is_ok());
        let mut changed = remote.clone();
        changed["base"]["sha"] = json!("c".repeat(40));
        assert!(check_human_review_snapshot(&job, &changed).is_err());
        changed = remote.clone();
        changed["base"]["ref"] = json!("release");
        assert!(check_human_review_snapshot(&job, &changed).is_err());
        changed = remote.clone();
        changed["number"] = json!(8);
        assert!(check_human_review_snapshot(&job, &changed).is_err());
        changed = remote.clone();
        changed["head"]["sha"] = json!("d".repeat(40));
        assert!(check_human_review_snapshot(&job, &changed).is_err());
        changed = remote.clone();
        changed["draft"] = json!(true);
        assert!(check_human_review_snapshot(&job, &changed).is_err());
        job.d.as_object_mut().unwrap().remove("steward_base_ref");
        assert!(check_human_review_snapshot(&job, &remote).is_err());
        job.d.as_object_mut().unwrap().remove("steward_base_sha");
        // Legacy jobs retain their pre-existing policy and checkout gates.
        assert!(human_review_base_evidence(&job).unwrap().is_none());
        job.d["steward_review_id"] = json!("coderabbit");
        assert!(human_review_base_evidence(&job).unwrap().is_none());
    }

    #[test]
    fn remote_branch_inventory_requires_exact_single_valid_ref(){
        let sha="a".repeat(40);
        let good=format!("{sha}\trefs/heads/fix/1");
        assert_eq!(remote_branch_sha(&good,"fix/1").unwrap(),Some(sha.clone()));
        assert_eq!(remote_branch_sha("","fix/1").unwrap(),None);
        for bad in [format!("{good}\n{good}"),format!("{sha}\trefs/heads/fix/2"),"bad\trefs/heads/fix/1".to_string(),format!("{sha} refs/heads/fix/1")] {
            assert!(remote_branch_sha(&bad,"fix/1").is_err());
        }
    }

    #[test]
    fn publication_branch_lease_never_overwrites_unrelated_fix(){
        let old="a".repeat(40);
        let candidate="b".repeat(40);
        let other="c".repeat(40);
        assert_eq!(submit_branch_lease("fix","fix/1",None,&candidate,"").unwrap().as_deref(),Some("--force-with-lease=refs/heads/fix/1:"));
        assert_eq!(submit_branch_lease("fix","fix/1",Some(&candidate),&candidate,"").unwrap(),None);
        assert!(submit_branch_lease("fix","fix/1",Some(&old),&candidate,&old).is_err());
        for kind in ["review","rebase"] {
            assert_eq!(submit_branch_lease(kind,"fix/1",Some(&old),&candidate,&old).unwrap(),Some(format!("--force-with-lease=refs/heads/fix/1:{old}")));
            assert_eq!(submit_branch_lease(kind,"fix/1",Some(&candidate),&candidate,&old).unwrap(),None);
            assert!(submit_branch_lease(kind,"fix/1",None,&candidate,&old).is_err());
            assert!(submit_branch_lease(kind,"fix/1",Some(&other),&candidate,&old).is_err());
            assert!(submit_branch_lease(kind,"fix/1",Some(&old),&candidate,"").is_err());
        }
        assert!(submit_branch_lease("fix","fix/1",None,"invalid","").is_err());
    }

    #[test]
    fn ci_evidence_persistence_rolls_back_ignored_mutated_or_cancelled_writes() {
        let db = crate::db::Db::mem();
        let original = json!({"ci_tree":"a".repeat(40),"ci_verified_at":1});
        let id = db.jnew("o/r",1,"review","PR","url","ci","test",original.clone(),Some(1),-1.0);
        let mut job = db.jg(id).unwrap();
        let previous = ci_job_data_raw(&db, &job).unwrap();
        job.d["ci_tree"] = Value::Null;
        job.d["ci_verified_at"] = Value::Null;
        for trigger in [
            "create trigger fault before update of d on jobs begin select raise(ignore); end;",
            "create trigger fault after update of d on jobs begin update jobs set d='{}' where id=new.id; end;",
            "create trigger fault after update of d on jobs begin update jobs set st='done' where id=new.id; end;",
            "create trigger fault after update of d on jobs begin insert into kv(k,v) values('kill:' || new.id,'true'); end;",
        ] {
            db.0.lock().unwrap().execute_batch(trigger).unwrap();
            assert!(persist_ci_job_data(&db, &job, &previous).is_err());
            let saved = db.jg(id).unwrap();
            assert_eq!(saved.d, original);
            assert!(!cancellation_requested(&db, id).unwrap());
            db.run("drop trigger fault", pa![]);
        }
        persist_ci_job_data(&db, &job, &previous).unwrap();
        assert_eq!(db.jg(id).unwrap().d, job.d);
        let cleared = job.d.clone();
        let current = ci_job_data_raw(&db, &job).unwrap();
        job.d["ci_tree"] = json!("b".repeat(40));
        job.d["ci_verified_at"] = json!(2);
        db.run("update jobs set st='drop' where id=?", pa![id]);
        assert!(persist_ci_job_data(&db, &job, &current).is_err());
        assert_eq!(db.jg(id).unwrap().d, cleared);
        db.run("update jobs set st='ci' where id=?", pa![id]);
        assert!(persist_ci_job_data(&db, &job, &previous).is_err());
        assert_eq!(db.jg(id).unwrap().d, cleared);
        db.run("update jobs set d=json_set(d,'$.concurrent',json('true')) where id=?", pa![id]);
        assert!(persist_ci_job_data(&db, &job, &current).is_err());
        assert_eq!(db.jg(id).unwrap().d["concurrent"], true);
        let latest = ci_job_data_raw(&db, &job).unwrap();
        job.d["concurrent"] = json!(true);
        persist_ci_job_data(&db, &job, &latest).unwrap();
        assert_eq!(db.jg(id).unwrap().d, job.d);
    }

    #[test]
    fn baseline_cache_write_rejects_stale_observations_and_rolls_back_faults() {
        let db = crate::db::Db::mem();
        let key = "cibase:o/r";
        let first = json!({"sha":"a".repeat(40),"red":true});
        let next = json!({"sha":"b".repeat(40),"red":false});
        assert_eq!(baseline_cache_raw(&db, key).unwrap(), None);
        for fault in [
            "create trigger cache_fault before insert on kv begin select raise(ignore); end;",
            "create trigger cache_fault after insert on kv begin update kv set v='{}' where k=new.k; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(persist_baseline_cache(&db, key, None, &first).is_err());
            assert_eq!(baseline_cache_raw(&db, key).unwrap(), None);
            db.run("drop trigger cache_fault", pa![]);
        }
        persist_baseline_cache(&db, key, None, &first).unwrap();
        let observed = baseline_cache_raw(&db, key).unwrap();
        assert_eq!(observed.as_deref(), Some(first.to_string().as_str()));
        assert!(persist_baseline_cache(&db, key, None, &next).is_err());
        for fault in [
            "create trigger cache_fault before update on kv begin select raise(ignore); end;",
            "create trigger cache_fault after update on kv begin delete from kv where k=new.k; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(persist_baseline_cache(&db, key, observed.as_deref(), &next).is_err());
            assert_eq!(baseline_cache_raw(&db, key).unwrap(), observed);
            db.run("drop trigger cache_fault", pa![]);
        }
        persist_baseline_cache(&db, key, observed.as_deref(), &next).unwrap();
        assert!(persist_baseline_cache(&db, key, observed.as_deref(), &first).is_err());
        assert_eq!(baseline_cache_raw(&db, key).unwrap(), Some(next.to_string()));
        db.run("update kv set v='not-json' where k=?", pa![key.to_string()]);
        let malformed = baseline_cache_raw(&db, key).unwrap();
        persist_baseline_cache(&db, key, malformed.as_deref(), &first).unwrap();
        assert_eq!(baseline_cache_raw(&db, key).unwrap(), Some(first.to_string()));
    }

    #[test]
    fn baseline_cache_requires_exact_tree_command_and_typed_result() {
        let baseline = ("a".repeat(40), "b".repeat(40));
        let command = "cargo test --locked";
        let row = json!({"evidence_version":BASELINE_EVIDENCE_VERSION,"sha":baseline.0,"tree":baseline.1,"command_sha256":ci_command_digest(command),"red":true,"n":["known"]});
        assert_eq!(baseline_ci_cache(&row, &baseline, command), Some((true, vec!["known".into()])));
        assert!(baseline_ci_cache(&row, &baseline, "cargo test").is_none());
        assert!(baseline_ci_cache(&row, &(baseline.0.clone(), "c".repeat(40)), command).is_none());
        assert!(baseline_ci_cache(&row, &("c".repeat(40), baseline.1.clone()), command).is_none());
        for key in ["evidence_version", "sha", "tree", "command_sha256", "red", "n"] {
            let mut changed = row.clone();
            changed.as_object_mut().unwrap().remove(key);
            assert!(baseline_ci_cache(&changed, &baseline, command).is_none(), "{key}");
        }
        for names in [json!(["known",null]), json!([""]), json!("known")] {
            let mut changed = row.clone();
            changed["n"] = names;
            assert!(baseline_ci_cache(&changed, &baseline, command).is_none());
        }
    }

    #[test]
    fn ci_budget_survives_reload_and_only_refunds_definitive_results() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 1, "review", "PR", "url", "ci", "test", json!({}), Some(1), -1.0);
        for stage in ["candidate", "baseline", "rerun"] {
            let mut job = db.jg(id).unwrap();
            let previous = ci_job_data_raw(&db, &job).unwrap();
            reserve_ci_budget(&mut job.d).unwrap();
            persist_ci_job_data(&db, &job, &previous).unwrap();
            let mut reloaded = db.jg(id).unwrap();
            let previous = ci_job_data_raw(&db, &reloaded).unwrap();
            assert_eq!(ci_budget_count(&reloaded.d), ci_budget_count(&job.d));
            let reason = settle_ci_budget(&mut reloaded.d, 101, "ECONNRESET\n[exit 101]")
                .unwrap()
                .unwrap();
            persist_ci_job_data(&db, &reloaded, &previous).unwrap();
            let error = ci_retry_error(&reloaded.d, stage, &reason);
            if stage == "rerun" {
                assert!(matches!(error, X::Drop(_)));
            } else {
                assert!(matches!(error, X::Defer(_)));
            }
        }
        let mut exhausted = db.jg(id).unwrap().d;
        assert_eq!(ci_budget_count(&exhausted), Some(CI_INFRA_BUDGET));
        assert!(reserve_ci_budget(&mut exhausted).is_err());
        assert_eq!(ci_budget_count(&exhausted), Some(CI_INFRA_BUDGET));

        let mut data = json!({"ci_infra_attempts":1});
        for (exit, output) in [(0, "ok\n[exit 0]"), (101, "test example ... FAILED\n[exit 101]")] {
            reserve_ci_budget(&mut data).unwrap();
            assert!(settle_ci_budget(&mut data, exit, output).unwrap().is_none());
            assert_eq!(ci_budget_count(&data), Some(1));
        }
        for value in [json!(null), json!(-1), json!(4), json!("1"), json!(true)] {
            let mut malformed = json!({"ci_infra_attempts":value});
            assert!(reserve_ci_budget(&mut malformed).is_err());
        }
    }

    #[test]
    fn shared_pr_ci_budget_survives_jobs_and_only_refunds_own_debt() {
        let db = crate::db::Db::mem();
        let first = db.jnew("O/R",1,"review","PR","","ci","",json!({}),Some(7),0.0);
        let second = db.jnew("o/r",2,"mergecheck","PR","","ci","",json!({}),Some(7),0.0);
        let unrelated = db.jnew("o/r",7,"review","PR","","ci","",json!({}),Some(8),0.0);
        let reserve = |id| {
            let mut j = db.jg(id).unwrap();
            let raw = ci_job_data_raw(&db,&j).unwrap();
            reserve_ci_budget(&mut j.d).unwrap();
            persist_ci_job_data(&db,&j,&raw)
        };
        assert!(reserve(first).unwrap());
        assert!(reserve(first).unwrap());
        assert!(reserve(second).unwrap());
        assert!(!reserve(second).unwrap());
        let mut stale = db.jg(second).unwrap();
        let raw = ci_job_data_raw(&db,&stale).unwrap();
        reserve_ci_budget(&mut stale.d).unwrap();
        db.run("update jobs set st='drop' where id=?",pa![second]);
        assert!(persist_ci_job_data(&db,&stale,&raw).is_err());
        db.run("update jobs set st='ci' where id=?",pa![second]);
        let mut j = db.jg(second).unwrap();
        assert!(matches!(ensure_pr_ci_budget(&db,&j),Err(X::Drop(_))));
        assert_eq!(ci_budget_count(&j.d),Some(1));
        let raw = ci_job_data_raw(&db,&j).unwrap();
        assert!(settle_ci_budget(&mut j.d,0,"ok\n[exit 0]").unwrap().is_none());
        db.0.lock().unwrap().execute_batch(
            "create trigger ci_budget_fault after update on jobs begin update ci_pr_budget set charged=0; end;",
        ).unwrap();
        assert!(persist_ci_job_data(&db,&j,&raw).is_err());
        assert_eq!(pr_ci_debt(&db.0.lock().unwrap(),&j).unwrap(),(3,1));
        db.run("drop trigger ci_budget_fault",pa![]);
        assert!(persist_ci_job_data(&db,&j,&raw).unwrap());
        assert_eq!(pr_ci_debt(&db.0.lock().unwrap(),&j).unwrap(),(2,0));
        assert!(reserve(second).unwrap());
        db.run("delete from jobs where id=?",pa![first]);
        let third = db.jnew("o/r",3,"rebase","PR","","ci","",json!({}),Some(7),0.0);
        assert!(!reserve(third).unwrap());
        assert!(reserve(unrelated).unwrap());
        assert_eq!(ci_budget_count(&db.jg(third).unwrap().d),Some(0));
    }

    #[test]
    fn shared_pr_ci_budget_serializes_independent_connections() {
        let path = std::env::temp_dir().join(format!("apollo-ci-race-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        let db = crate::db::Db::open(&file).unwrap();
        let first = db.jnew("o/r",1,"review","PR","","ci","",json!({}),Some(7),0.0);
        let second = db.jnew("o/r",2,"mergecheck","PR","","ci","",json!({}),Some(7),0.0);
        let third = db.jnew("O/R",3,"rebase","PR","","ci","",json!({}),Some(7),0.0);
        for _ in 0..2 {
            let mut j = db.jg(first).unwrap();
            let raw = ci_job_data_raw(&db,&j).unwrap();
            reserve_ci_budget(&mut j.d).unwrap();
            assert!(persist_ci_job_data(&db,&j,&raw).unwrap());
        }
        let left = crate::db::Db::open(&file).unwrap();
        let right = crate::db::Db::open(&file).unwrap();
        let mut a = left.jg(second).unwrap();
        let mut b = right.jg(third).unwrap();
        let raw_a = ci_job_data_raw(&left,&a).unwrap();
        let raw_b = ci_job_data_raw(&right,&b).unwrap();
        reserve_ci_budget(&mut a.d).unwrap();
        reserve_ci_budget(&mut b.d).unwrap();

        // Deterministically force a genuine SQLite write-lock conflict,
        // rather than relying on scheduling or a shared Rust mutex.
        left.0.lock().unwrap().busy_timeout(std::time::Duration::ZERO).unwrap();
        {
            let mut lock = db.0.lock().unwrap();
            let tx = lock.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            let error = persist_ci_job_data(&left,&a,&raw_a).unwrap_err();
            assert!(matches!(error,rusqlite::Error::SqliteFailure(e,_) if e.code==rusqlite::ErrorCode::DatabaseBusy));
            tx.rollback().unwrap();
        }
        assert_eq!(ci_job_data_raw(&left,&a).unwrap(),raw_a);
        assert_eq!(pr_ci_debt(&left.0.lock().unwrap(),&a).unwrap(),(2,0));
        left.0.lock().unwrap().busy_timeout(std::time::Duration::from_secs(5)).unwrap();

        // Both contenders have read their old snapshots before either writes.
        let barrier = std::sync::Barrier::new(2);
        let (won_a,won_b) = std::thread::scope(|scope| {
            let one = scope.spawn(|| {
                barrier.wait();
                persist_ci_job_data(&left,&a,&raw_a).unwrap()
            });
            let two = scope.spawn(|| {
                barrier.wait();
                persist_ci_job_data(&right,&b,&raw_b).unwrap()
            });
            (one.join().unwrap(),two.join().unwrap())
        });
        assert_ne!(won_a,won_b);
        std::mem::drop(left);
        std::mem::drop(right);
        std::mem::drop(db);
        {
            let reopened = crate::db::Db::open(&file).unwrap();
            let a = reopened.jg(second).unwrap();
            let b = reopened.jg(third).unwrap();
            assert_eq!(ci_budget_count(&a.d),Some(u64::from(won_a)));
            assert_eq!(ci_budget_count(&b.d),Some(u64::from(won_b)));
            assert_eq!(pr_ci_debt(&reopened.0.lock().unwrap(),&a).unwrap(),(3,i64::from(won_a)));
            assert_eq!(pr_ci_debt(&reopened.0.lock().unwrap(),&b).unwrap(),(3,i64::from(won_b)));
            assert!(matches!(ensure_pr_ci_budget(&reopened,&a),Err(X::Drop(_))));
            assert!(matches!(ensure_pr_ci_budget(&reopened,&b),Err(X::Drop(_))));
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn shared_pr_ci_reservation_survives_abrupt_process_exit() {
        const CHILD_DB: &str = "APOLLO_TEST_CI_BUDGET_EXIT_DB";
        const CHILD_JOB: &str = "APOLLO_TEST_CI_BUDGET_EXIT_JOB";
        if let Some(file) = std::env::var_os(CHILD_DB) {
            let id: i64 = std::env::var(CHILD_JOB).unwrap().parse().unwrap();
            let db = crate::db::Db::open(std::path::Path::new(&file)).unwrap();
            let mut job = db.jg(id).unwrap();
            let raw = ci_job_data_raw(&db,&job).unwrap();
            reserve_ci_budget(&mut job.d).unwrap();
            assert!(persist_ci_job_data(&db,&job,&raw).unwrap());
            // Exit before settlement, without running SQLite/Rust destructors.
            // No network, daemon or remote CI command is involved.
            std::process::exit(73);
        }
        let path = std::env::temp_dir().join(format!("apollo-ci-exit-{}",rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        let (first,second) = {
            let db = crate::db::Db::open(&file).unwrap();
            let first = db.jnew("o/r",1,"review","PR","","ci","",json!({}),Some(7),0.0);
            let second = db.jnew("o/r",2,"mergecheck","PR","","ci","",json!({}),Some(7),0.0);
            for _ in 0..2 {
                let mut job = db.jg(first).unwrap();
                let raw = ci_job_data_raw(&db,&job).unwrap();
                reserve_ci_budget(&mut job.d).unwrap();
                assert!(persist_ci_job_data(&db,&job,&raw).unwrap());
            }
            (first,second)
        };
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact","pipe::t::shared_pr_ci_reservation_survives_abrupt_process_exit","--nocapture"])
            .env(CHILD_DB,&file)
            .env(CHILD_JOB,second.to_string())
            .output()
            .unwrap();
        assert_eq!(output.status.code(),Some(73),"child stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
        {
            let db = crate::db::Db::open(&file).unwrap();
            let a = db.jg(first).unwrap();
            let b = db.jg(second).unwrap();
            assert_eq!(ci_budget_count(&a.d),Some(2));
            assert_eq!(ci_budget_count(&b.d),Some(1));
            assert_eq!(pr_ci_debt(&db.0.lock().unwrap(),&b).unwrap(),(3,1));
            let third = db.jnew("O/R",3,"rebase","PR","","ci","",json!({}),Some(7),0.0);
            let mut job = db.jg(third).unwrap();
            let raw = ci_job_data_raw(&db,&job).unwrap();
            assert!(matches!(ensure_pr_ci_budget(&db,&job),Err(X::Drop(_))));
            reserve_ci_budget(&mut job.d).unwrap();
            assert!(!persist_ci_job_data(&db,&job,&raw).unwrap());
            assert_eq!(ci_job_data_raw(&db,&job).unwrap(),raw);
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn interrupted_ci_reservations_survive_database_reopen() {
        let path = std::env::temp_dir().join(format!("apollo-ci-budget-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        let id = {
            let db = crate::db::Db::open(&file).unwrap();
            db.jnew("o/r", 1, "review", "PR", "url", "ci", "test", json!({}), Some(1), -1.0)
        };
        for used in 0..CI_INFRA_BUDGET {
            let db = crate::db::Db::open(&file).unwrap();
            let mut job = db.jg(id).unwrap();
            let previous = ci_job_data_raw(&db, &job).unwrap();
            assert_eq!(available_ci_budget(&job.d).unwrap(), used);
            reserve_ci_budget(&mut job.d).unwrap();
            persist_ci_job_data(&db, &job, &previous).unwrap();
            // Close without settlement, modelling an outstanding reservation.
        }
        {
            let db = crate::db::Db::open(&file).unwrap();
            let job = db.jg(id).unwrap();
            assert_eq!(ci_budget_count(&job.d), Some(CI_INFRA_BUDGET));
            assert!(matches!(available_ci_budget(&job.d), Err(X::Drop(_))));
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn infrastructure_failures_cannot_establish_known_baseline_tests() {
        let red = "test example ... FAILED\n[exit 101]";
        assert_eq!(baseline_ci_result(101, red), Some((true, vec!["example".into()])));
        assert_eq!(baseline_ci_result(0, "test example ... FAILED\n[exit 0]"), Some((false, vec![])));
        assert_eq!(baseline_ci_result(1, "error: build failed\n[exit 1]"), Some((true, vec![])));
        for (exit, output) in [
            (124, "test example ... FAILED\n[exit 124]"),
            (137, "test example ... FAILED\n[exit 137]"),
            (101, "test example ... FAILED\nNo space left on device\n[exit 101]"),
            (101, "test example ... FAILED\nECONNRESET\n[exit 101]"),
            (101, "test example ... FAILED\nfailed to download from registry\n[exit 101]"),
            (-1, "test example ... FAILED\n[CI transport or cleanup incomplete: 255]"),
            (0, "no trailer"),
        ] {
            assert!(ci_infrastructure_failure(exit, output).is_some(), "{output}");
            assert!(baseline_ci_result(exit, output).is_none(), "{output}");
        }
        let baseline = ("a".repeat(40), "b".repeat(40));
        let command = "cargo test";
        let mut cached = json!({"evidence_version":1,"sha":baseline.0,"tree":baseline.1,"command_sha256":ci_command_digest(command),"red":true,"n":["example"]});
        assert!(baseline_ci_cache(&cached, &baseline, command).is_none());
        cached["evidence_version"] = json!(BASELINE_EVIDENCE_VERSION);
        assert_eq!(baseline_ci_cache(&cached, &baseline, command), Some((true, vec!["example".into()])));
        cached["red"] = json!(false);
        assert!(baseline_ci_cache(&cached, &baseline, command).is_none());
        cached["n"] = json!([]);
        assert_eq!(baseline_ci_cache(&cached, &baseline, command), Some((false, vec![])));
    }

    #[test]
    fn ci_snapshot_requires_exact_head_and_tree_across_attempts() {
        let head = "a".repeat(40);
        let tree = "b".repeat(40);
        let moved = "c".repeat(40);
        let expected = parse_ci_snapshot(&format!("{head}\n{tree}")).unwrap();
        assert!(require_ci_snapshot(&expected, &expected).is_ok());
        assert!(require_ci_snapshot(&expected, &(moved.clone(), tree.clone())).is_err());
        assert!(require_ci_snapshot(&expected, &(head.clone(), moved)).is_err());
        for invalid in [
            head.clone(),
            format!("{head}\ninvalid"),
            format!("{head}\n{tree}\n{head}"),
            String::new(),
        ] {
            assert!(parse_ci_snapshot(&invalid).is_err());
        }
    }

    #[test]
    fn gate_requires_current_tree_and_regression_proof_after_rebase() {
        let head = "a".repeat(40);
        let tree = "b".repeat(40);
        let snapshot = (head.clone(), tree.clone());
        let mut job = Job::of(json!({"kind":"fix","d":{
            "ci_tree":tree,"ci_verified_at":100,
            "proof":{"b_exit":0,"fix_commit":head}
        }}));
        assert!(gate_ci_current(&job, &snapshot));
        assert!(!gate_ci_current(&job, &("c".repeat(40), tree.clone())));
        assert!(!gate_ci_current(&job, &(head.clone(), "c".repeat(40))));
        job.d["proof"]["b_exit"] = json!(1);
        assert!(!gate_ci_current(&job, &snapshot));
        job.d["proof"]["b_exit"] = json!(0);
        job.d["sq"] = json!(true);
        assert!(gate_ci_current(&job, &("c".repeat(40), tree.clone())));
        crate::db::invalidate_gate_ci(&mut job.d);
        assert!(!gate_ci_current(&job, &snapshot));
        assert!(job.d["ci_evidence"].is_null());
        assert_eq!(job.d["known"], json!([]));
        job.d["ci_tree"] = json!(tree);
        assert!(!gate_ci_current(&job, &snapshot));
        job.d["ci_verified_at"] = json!(101);
        assert!(gate_ci_current(&job, &snapshot));
        assert!(!gate_ci_current(&job, &("invalid".into(), tree)));
    }

    #[test]
    fn publication_refspec_requires_recorded_and_imported_tree_identity() {
        let sha = "a".repeat(40);
        let tree = "b".repeat(40);
        let other = "c".repeat(40);
        let mut job = Job::of(json!({"kind":"review","d":{
            "ci_tree":tree,"publish_tree":tree,"ci_verified_at":100
        }}));
        assert_eq!(
            tested_publication_refspec(&job, &sha, &tree, "fix/1").unwrap(),
            format!("{sha}:refs/heads/fix/1")
        );
        assert!(tested_publication_refspec(&job, &sha, &other, "fix/1").is_err());
        assert!(tested_publication_refspec(&job, "refs/ao/push/1", &tree, "fix/1").is_err());
        for key in ["ci_tree", "publish_tree", "ci_verified_at"] {
            let old = job.d[key].clone();
            job.d[key] = Value::Null;
            assert!(tested_publication_refspec(&job, &sha, &tree, "fix/1").is_err());
            job.d[key] = old;
        }
        job.d["ci_verified_at"] = json!(0);
        assert!(tested_publication_refspec(&job, &sha, &tree, "fix/1").is_err());
    }

    #[test]
    fn actual_git_lease_rejects_branch_created_or_changed_after_observation(){
        let root=std::env::temp_dir().join(format!("apollo-lease-{}",hex::encode(rand::random::<[u8;8]>())));
        std::fs::create_dir_all(&root).unwrap();
        let git=|args:&[&str]| std::process::Command::new("git").args(args).current_dir(&root).output().unwrap();
        let ok=|args:&[&str]| {
            let out=git(args);
            assert!(out.status.success(),"{args:?}: {}",String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        ok(&["init","-q","-b","main","work"]);
        ok(&["init","-q","--bare","remote.git"]);
        ok(&["-C","work","-c","user.name=fixture","-c","user.email=fixture@example.test","commit","-q","--allow-empty","-m","first"]);
        let first=ok(&["-C","work","rev-parse","HEAD"]);
        ok(&["-C","work","-c","user.name=fixture","-c","user.email=fixture@example.test","commit","-q","--allow-empty","-m","second"]);
        let second=ok(&["-C","work","rev-parse","HEAD"]);
        let branch="fix/1";
        let target="refs/heads/fix/1";
        let absent=remote_branch_sha(&ok(&["-C","work","ls-remote","--refs","../remote.git",target]),branch).unwrap();
        assert!(absent.is_none());
        let lease=submit_branch_lease("fix",branch,absent.as_deref(),&second,"").unwrap().unwrap();
        ok(&["-C","work","push","-q","../remote.git",&format!("{first}:{target}")]);
        assert!(!git(&["-C","work","push","-q",&lease,"../remote.git",&format!("{second}:{target}")]).status.success());
        assert_eq!(ok(&["--git-dir=remote.git","rev-parse",target]),first);
        let lease=submit_branch_lease("review",branch,Some(&first),&second,&first).unwrap().unwrap();
        ok(&["-C","work","push","-q",&lease,"../remote.git",&format!("{second}:{target}")]);
        assert!(!git(&["-C","work","push","-q",&lease,"../remote.git",&format!("{first}:{target}")]).status.success());
        assert_eq!(ok(&["--git-dir=remote.git","rev-parse",target]),second);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mergecheck_completion_is_atomic_and_rejects_revoked_policy() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_,auto_merge,local_merge,ci) values('o/r',1,1,1,'cargo test')", pa![]);
        let activation = db.one("select merge_activation from rp", pa![]).unwrap()["merge_activation"].clone();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let tree = "c".repeat(40);
        let data = json!({"merge_activation":activation,"expected_head":head,"expected_base":base,"author":"author"});
        let id = db.jnew("o/r",1,"mergecheck","PR","url","review","pending",data.clone(),Some(1),-5.0);
        let mut job = db.jg(id).unwrap();
        job.d["published_sha"] = json!(head);
        job.d["base"] = json!(base);
        job.d["ci_tree"] = json!(tree);
        job.d["publish_tree"] = json!(tree);
        job.d["ci_verified_at"] = json!(100);
        job.d["ci_evidence"] = json!({"command":"cargo test","exit":0,"candidate":head});
        job.d["last_review"] = json!({"model":"reviewer","t":101,"verdict":{"ok":true}});
        for fault in [
            "create trigger fail_finish before update on jobs when new.st='done' begin select raise(ignore); end;",
            "create trigger fail_finish after update on jobs when new.st='done' begin update jobs set d='{}' where id=new.id; end;",
            "create trigger fail_finish after update on jobs when new.st='done' begin update rp set local_merge=0; end;",
            "create trigger fail_finish after update on jobs when new.st='done' begin insert into kv(k,v) values('kill:' || new.id,'true'); end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(finish_mergecheck(&db,&job).is_err());
            let saved = db.jg(id).unwrap();
            assert_eq!(saved.st,"review");
            assert_eq!(saved.d,data);
            assert_eq!(db.n("select local_merge from rp",pa![]),1);
            assert!(!cancellation_requested(&db,id).unwrap());
            db.run("drop trigger fail_finish",pa![]);
        }
        db.ks(&format!("kill:{id}"),&json!(true));
        assert!(!finish_mergecheck(&db,&job).unwrap());
        db.ks(&format!("kill:{id}"),&json!(false));
        db.run("update rp set local_merge=0",pa![]);
        db.run("update rp set local_merge=1",pa![]);
        assert!(!finish_mergecheck(&db,&job).unwrap());
        assert_eq!(db.jg(id).unwrap().d,data);
        let activation = db.one("select merge_activation from rp",pa![]).unwrap()["merge_activation"].clone();
        job.d["merge_activation"] = activation.clone();
        let mut saved = db.jg(id).unwrap();
        saved.d["merge_activation"] = activation;
        db.jd(&saved);
        assert!(finish_mergecheck(&db,&job).unwrap());
        let saved = db.jg(id).unwrap();
        assert_eq!(saved.st,"done");
        assert_eq!(saved.d,job.d);
        assert!(!finish_mergecheck(&db,&job).unwrap());
    }

    #[test]
    fn mergecheck_activation_rejects_legacy_and_revoked_jobs() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_,auto_merge,local_merge,ci) values('o/r',1,1,1,'cargo test')", pa![]);
        let mut job = Job::of(json!({"kind":"mergecheck","repo":"o/r","pr":1,"d":{}}));
        assert!(mergecheck_authorized(&db, &job).is_err());
        job.d["merge_activation"] = db.one("select merge_activation from rp", pa![]).unwrap()["merge_activation"].clone();
        assert!(mergecheck_authorized(&db, &job).is_ok());
        for change in [
            "update rp set auto_merge=0",
            "update rp set auto_merge=1",
            "update rp set local_merge=0",
            "update rp set local_merge=1",
            "update rp set ci='cargo test --locked'",
            "update rp set ci='cargo test'",
        ] {
            db.run(change, pa![]);
            assert!(mergecheck_authorized(&db, &job).is_err());
        }
        job.d["merge_activation"] = db.one("select merge_activation from rp", pa![]).unwrap()["merge_activation"].clone();
        assert!(mergecheck_authorized(&db, &job).is_ok());
    }

    #[test]
    fn steward_rebase_activation_is_revoked_even_after_reenable() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_,steward_repair) values('o/r',1,0)", pa![]);
        db.run("insert into prs(repo,num,st) values('o/r',1,'open')", pa![]);
        let token = db.one("select steward_activation from rp", pa![]).unwrap()["steward_activation"].clone();
        let mut job = Job::of(json!({"kind":"rebase","repo":"o/r","pr":1,"d":{
            "steward_rebase_base_ref":"main","steward_rebase_base_sha":"a".repeat(40),
            "steward_rebase_activation":token
        }}));
        assert!(steward_rebase_authorized(&db, &job).is_ok());
        db.run("update rp set on_=0", pa![]);
        assert!(steward_rebase_authorized(&db, &job).is_err());
        db.run("update rp set on_=1", pa![]);
        assert!(steward_rebase_authorized(&db, &job).is_err());
        job.d["steward_rebase_activation"] = db.one("select steward_activation from rp", pa![]).unwrap()["steward_activation"].clone();
        assert!(steward_rebase_authorized(&db, &job).is_ok());
        db.run("update prs set st='closed'", pa![]);
        assert!(steward_rebase_authorized(&db, &job).is_err());
        db.run("update prs set st='open'", pa![]);
        db.run("delete from rp", pa![]);
        db.run("insert into rp(full,on_,steward_repair) values('o/r',1,0)", pa![]);
        assert!(steward_rebase_authorized(&db, &job).is_err());
        job.d.as_object_mut().unwrap().remove("steward_rebase_activation");
        assert!(steward_rebase_authorized(&db, &job).is_err());
        job.d = json!({});
        assert!(steward_rebase_authorized(&db, &job).is_ok());
    }

    #[test]
    fn steward_rebase_work_requires_original_observation_but_reconciliation_does_not() {
        let db = crate::db::Db::mem();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let updated = "2026-01-01T00:00:00Z";
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let metadata = json!({"watcher_head":head,"watcher_base_sha":base,"base":"main","default_branch":"main"});
        db.run("insert into prs(repo,num,st,upd,d) values('o/r',1,'open',?,?)", pa![updated.to_string(), metadata.to_string()]);
        let token = db.one("select steward_activation from rp", pa![]).unwrap()["steward_activation"].clone();
        let mut job = Job::of(json!({"kind":"rebase","repo":"o/r","pr":1,"d":{
            "steward_rebase_base_ref":"main","steward_rebase_base_sha":base,
            "steward_rebase_activation":token,"watcher_observed_head":head,
            "watcher_observed_at":updated
        }}));
        assert!(steward_rebase_work_authorized(&db, &job).is_ok());
        for (key, value) in [
            ("watcher_head", json!("c".repeat(40))),
            ("watcher_base_sha", json!("c".repeat(40))),
            ("base", json!("release")),
            ("default_branch", json!("release")),
            ("watcher_base_sha", Value::Null),
        ] {
            let mut changed = metadata.clone();
            changed[key] = value;
            db.run("update prs set d=?", pa![changed.to_string()]);
            assert!(steward_rebase_work_authorized(&db, &job).is_err(), "{key}");
            assert!(steward_rebase_authorized(&db, &job).is_ok());
            db.run("update prs set d=?", pa![metadata.to_string()]);
            assert!(steward_rebase_work_authorized(&db, &job).is_ok());
        }
        db.run("update prs set upd='2026-01-02T00:00:00Z'", pa![]);
        assert!(steward_rebase_work_authorized(&db, &job).is_err());
        assert!(steward_rebase_authorized(&db, &job).is_ok());
        db.run("update prs set upd=?", pa![updated.to_string()]);
        job.d.as_object_mut().unwrap().remove("watcher_observed_head");
        assert!(steward_rebase_work_authorized(&db, &job).is_err());
        job.d = json!({});
        assert!(steward_rebase_work_authorized(&db, &job).is_ok());
    }

    #[test]
    fn steward_rebase_requires_exact_base_at_execution_and_publication() {
        let sha = "a".repeat(40);
        let mut job = Job::of(json!({"kind":"rebase","d":{
            "steward_rebase_base_ref":"main","steward_rebase_base_sha":sha
        }}));
        assert!(rebase_base_matches(&job, "main", &sha).is_ok());
        assert!(rebase_base_matches(&job, "release", &sha).is_err());
        assert!(rebase_base_matches(&job, "main", &"b".repeat(40)).is_err());
        assert!(rebase_base_matches(&job, "main", "invalid").is_err());
        job.d["steward_rebase_base_sha"] = Value::Null;
        assert!(rebase_base_matches(&job, "main", &sha).is_err());
        job.d.as_object_mut().unwrap().remove("steward_rebase_base_sha");
        assert!(rebase_base_matches(&job, "main", &sha).is_err());
        job.d = json!({});
        assert!(rebase_base_matches(&job, "main", &sha).is_ok());
    }

    #[test]
    fn rebase_target_is_pinned_and_legacy_requires_a_valid_sha() {
        let approved = "a".repeat(40);
        let moved = "b".repeat(40);
        let mut job = Job::of(json!({"kind":"rebase","d":{
            "steward_rebase_base_ref":"main","steward_rebase_base_sha":approved
        }}));
        assert_eq!(rebase_target(&job, "main", &approved).unwrap(), approved);
        assert!(rebase_target(&job, "main", &moved).is_err());
        assert!(rebase_target(&job, "release", &approved).is_err());
        job.d = json!({});
        assert_eq!(rebase_target(&job, "main", &approved).unwrap(), approved);
        for invalid in ["origin/main", "", "--onto"] {
            assert!(rebase_target(&job, "main", invalid).is_err());
        }
    }

    #[test]
    fn review_publication_requires_original_open_pr_and_exact_head(){
        let source="a".repeat(40);
        let candidate="b".repeat(40);
        let mut pr=json!({"number":7,"state":"open","base":{"repo":{"full_name":"upstream/r"}},"head":{"repo":{"full_name":"o/r"},"ref":"fix","sha":source}});
        assert!(review_publish_target_matches(&pr,"upstream/r",7,"o/r","fix",&source,&candidate));
        pr["head"]["sha"]=json!(candidate);
        assert!(review_publish_target_matches(&pr,"upstream/r",7,"o/r","fix",&source,&candidate));
        for wrong in [json!(8),json!("7"),Value::Null,json!(0)] {
            let mut changed=pr.clone();
            changed["number"]=wrong;
            assert!(!review_publish_target_matches(&changed,"upstream/r",7,"o/r","fix",&source,&candidate));
        }
        assert!(!review_publish_target_matches(&pr,"other/r",7,"o/r","fix",&source,&candidate));
        let mut missing=pr.clone();
        missing["base"]["repo"]=Value::Null;
        assert!(!review_publish_target_matches(&missing,"upstream/r",7,"o/r","fix",&source,&candidate));
        assert!(!review_publish_target_matches(&pr,"upstream/r",0,"o/r","fix",&source,&candidate));
        pr["head"]["sha"]=json!("c".repeat(40));
        assert!(!review_publish_target_matches(&pr,"upstream/r",7,"o/r","fix",&source,&candidate));
        pr["head"]["sha"]=json!(source);
        assert!(!review_publish_target_matches(&pr,"upstream/r",7,"other/r","fix",&source,&candidate));
        assert!(!review_publish_target_matches(&pr,"upstream/r",7,"o/r","other",&source,&candidate));
        pr["state"]=json!("closed");
        assert!(!review_publish_target_matches(&pr,"upstream/r",7,"o/r","fix",&source,&candidate));
    }

    #[test]
    fn review_checkout_matches_bound_head_including_steward_and_legacy(){
        let head="a".repeat(40);
        let other="b".repeat(40);
        let mut j=Job::of(json!({"kind":"review","d":{"source_head":head}}));
        assert!(check_review_checkout(&j,&head).is_ok());
        assert!(check_review_checkout(&j,&other).is_err());
        j.d["steward_head"]=json!(other);
        assert!(check_review_checkout(&j,&head).is_err());
        j.d=json!({"steward_head":head});
        assert!(check_review_checkout(&j,&head).is_ok());
        j.d=json!({});
        assert!(check_review_checkout(&j,&other).is_ok());
        j.d=json!({"source_head":"invalid"});
        assert!(check_review_checkout(&j,&other).is_err());
    }

    #[test]
    fn watcher_rebase_requires_its_observed_head(){
        let head="a".repeat(40);
        let other="b".repeat(40);
        let mut j=Job::of(json!({"kind":"rebase","d":{"watcher_observed_head":head}}));
        assert!(check_review_checkout(&j,&head).is_ok());
        assert!(check_review_checkout(&j,&other).is_err());
        j.d["watcher_observed_head"]=Value::Null;
        assert!(check_review_checkout(&j,&head).is_err());
        j.d=json!({});
        assert!(check_review_checkout(&j,&other).is_ok());
    }

    #[test]
    fn zero_repo_pr_limits_mean_unlimited() {
        assert!(!repo_limit_reached(178, 20, 0, 0));
        assert!(!repo_limit_reached(178, 20, 0, 25));
        assert!(!repo_limit_reached(178, 20, 180, 0));
    }

    #[test]
    fn positive_repo_pr_limits_still_apply() {
        assert!(repo_limit_reached(180, 0, 180, 0));
        assert!(repo_limit_reached(0, 1, 0, 1));
        assert!(!repo_limit_reached(179, 0, 180, 1));
    }

    #[test]
    fn host_retry_backoff_is_bounded_and_manual_priority_preserves_phase_order() {
        assert_eq!(host_retry_delay(1),30_000);
        assert_eq!(host_retry_delay(2),60_000);
        assert_eq!(host_retry_delay(5),480_000);
        assert_eq!(host_retry_delay(20),480_000);
        let fix=json!({"st":"ready","kind":"fix","manual_priority":0,"d":{"issue_priority":3}});
        let other=json!({"st":"ready","kind":"fix","d":{"issue_priority":1}});
        let review=json!({"st":"ready","kind":"review"});
        assert!(pick_rank(&fix, 0)<pick_rank(&other, 0));
        assert!(pick_rank(&review, 0)<pick_rank(&fix, 0));
    }

    #[test]
    fn idle_lane_wakes_near_persisted_retry_without_early_admission() {
        let db = crate::db::Db::mem();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let at = 100_000;
        assert_eq!(lane_poll_delay(&a, at, at), 20_000);
        let id = a.db.jnew(
            "o/r",
            1,
            "fix",
            "waiting",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        let terminal = a.db.jnew(
            "o/r",
            2,
            "fix",
            "done",
            "",
            "done",
            "",
            json!({}),
            None,
            0.0,
        );
        a.db.run(
            "insert into job_schedule(job,retry_after) values(?,?),(?,?)",
            pa![id, at + 5_000, terminal, at + 500],
        );
        assert_eq!(lane_poll_delay(&a, at, at), 5_000);
        assert_eq!(lane_poll_delay(&a, at + 4_900, at + 4_900), 1_000);
        assert!(!a.db.schedule_eligible(id, "o/r", at + 4_999).unwrap());
        assert!(a.db.schedule_eligible(id, "o/r", at + 5_000).unwrap());
        assert_eq!(lane_poll_delay(&a, at + 5_000, at + 5_000), 20_000);
        // The deadline expired during remote selection, not before it.
        assert_eq!(lane_poll_delay(&a, at, at + 5_000), 1_000);
        assert_eq!(lane_poll_delay(&a, at, at + 7_000), 1_000);
        a.db.run("alter table job_schedule rename to saved_schedule", pa![]);
        assert_eq!(lane_poll_delay(&a, at, at), 20_000);
        assert!(a.db.schedule_eligible(id, "o/r", at + 5_000).is_err());
    }

    #[tokio::test]
    async fn lane_event_registered_before_wait_is_not_lost() {
        let signal = tokio::sync::Notify::new();
        let wake = signal.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        signal.notify_waiters();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                wait_for_lane_event(wake, 20_000),
            )
            .await
            .unwrap()
        );
        assert!(!wait_for_lane_event(signal.notified(), 1).await);
    }

    #[tokio::test]
    async fn picker_releases_lane_for_other_repo_during_durable_defer() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ssh,ln,dk,on_) values('local','',1,0,1)", pa![]);
        db.run("insert into rp(full,ci,on_,maxo,maxd) values('o/a','true',1,0,0),('o/b','true',1,0,0)", pa![]);
        let approved = json!({"h":"local","ap":true,"deferred_checkpoint":"submit"});
        let first = db.jnew("o/a",1,"fix","approved","","submit","",approved.clone(),None,0.0);
        let other = db.jnew("o/b",2,"fix","independent","","ready","",json!({}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let deadline = now().saturating_add(3_600_000);
        let observed = a.db.observe_retry(first).unwrap();
        a.db.defer_host_retry(&observed,&observed.job,deadline,"fixture offline").unwrap();
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(other));
        assert!(!a.lk.lock().unwrap().contains(&first));
        assert_eq!(a.db.jg(first).unwrap().d,approved);
        assert_eq!(a.db.try_n("select retry_after from job_schedule where job=?",pa![first]).unwrap(),deadline);
        assert_eq!(a.db.try_n("select count(*) from job_schedule where job=? and admitted_at>0",pa![first]).unwrap(),0);
        assert!(a.lk.lock().unwrap().remove(&other));
        assert!(a.act.lock().unwrap().remove("o/b local"));
        a.db.jset(other,&[("st",json!("done"))]);
        assert_eq!(pick(&a,"local",false).await,None);
        // Explicit fixture clock advancement: do not sleep or change the
        // production backoff. The normal admission consumes the due receipt.
        a.db.run("update job_schedule set retry_after=0 where job=?",pa![first]);
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(first));
        assert_eq!(a.db.jg(first).unwrap().d,approved);
        assert_eq!(pick(&a,"local",false).await,None);
        assert_eq!(a.db.try_n("select count(*) from job_schedule where job=? and admitted_at>0 and retry_after=0 and retry_reason=''",pa![first]).unwrap(),1);
    }

    #[tokio::test]
    async fn repository_budget_deferral_preserves_candidate_and_allows_other_repo() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ssh,ln,dk,on_) values('local','',1,0,1)", pa![]);
        db.run("insert into rp(full,ci,on_,maxo,maxd,bud) values('o/a','true',1,0,0,1.0),('o/b','true',1,0,0,0.0)", pa![]);
        let checkpoint = json!({
            "h":"local","br":"candidate","rs":true,"ap":true,
            "f0":{"title":"verified candidate"},
            "proof":{"b_exit":0,"fix_commit":"a".repeat(40)}
        });
        let first = db.jnew("o/a",1,"fix","candidate","","ready","",checkpoint.clone(),None,0.0);
        let other = db.jnew("o/b",2,"fix","independent","","ready","",json!({}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        assert!(admit(&a,"o/a","local",first));
        a.db.jset(first,&[("st",json!("review"))]);
        // Budget is exhausted after the lane was admitted.
        a.db.run("insert into cost(day,repo,sub,usd) values(?,'o/a',0,1.0)",pa![crate::db::day()]);
        let ledger = a.db.try_all("select * from cost",pa![]).unwrap();
        let job = a.db.jg(first).unwrap();
        let mut request = Ask::new("reviewer","codex:".into(),"fixture".into(),"fixture".into());
        request.job = Some(first);
        let result = tokio::time::timeout(std::time::Duration::from_secs(2),
            stage(&a,&job,"reviewer",|| ask(&a,request.clone()))).await;
        let Ok(Err(X::Defer(reason))) = result else {
            panic!("budget must defer through stage, got {result:?}");
        };
        assert!(reason.contains("o/a reached its daily budget"));
        assert_eq!(a.db.try_all("select * from cost",pa![]).unwrap(),ledger);

        // Exercise the same retry transition and lane-release sequence as go/lane.
        let observed = a.db.observe_retry(first).unwrap();
        let mut deferred = observed.job.clone();
        let delay = deferred_delay(&mut deferred,false,true,false);
        let deadline = now().saturating_add(delay);
        a.db.defer_host_retry(&observed,&deferred,deadline,&reason).unwrap();
        assert!(a.act.lock().unwrap().remove("o/a local"));
        assert!(a.lk.lock().unwrap().remove(&first));
        let waiting = a.db.jg(first).unwrap();
        assert_eq!(waiting.st,"ready");
        assert_eq!(waiting.d["deferred_checkpoint"],"verified");
        for key in ["h","br","rs","ap","f0","proof"] {
            assert_eq!(waiting.d[key],checkpoint[key],"{key}");
        }
        assert_eq!(a.db.try_n("select retry_after from job_schedule where job=?",pa![first]).unwrap(),deadline);
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(other));
        assert!(a.lk.lock().unwrap().remove(&other));
        assert!(a.act.lock().unwrap().remove("o/b local"));
        a.db.jset(other,&[("st",json!("done"))]);
        a.db.run("update rp set bud=2.0 where full='o/a'",pa![]);
        assert_eq!(pick(&a,"local",false).await,None);
        // Advance the persisted retry deadline in the fixture, not wall time.
        a.db.run("update job_schedule set retry_after=0 where job=?",pa![first]);
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(first));
        assert_eq!(a.db.jg(first).unwrap().d,waiting.d);
        assert_eq!(a.db.try_all("select * from cost",pa![]).unwrap(),ledger);
        assert_eq!(pick(&a,"local",false).await,None);
    }

    #[tokio::test]
    async fn transient_submission_errors_defer_without_replaying_stage() {
        for (initial, persisted, limit) in [
            ("review", "gate", false),
            ("submit", "gate", true),
            ("gate", "submit", false),
        ] {
            let db = crate::db::Db::mem();
            db.run("insert into rp(full,ci,on_) values('o/r','true',1)", pa![]);
            let data = json!({
                "h":"local","br":"candidate","ap":true,
                "f0":{"title":"verified candidate"},
                "proof":{"b_exit":0,"fix_commit":"a".repeat(40)}
            });
            let id = db.jnew("o/r",1,"fix","fixture","","ready","",data.clone(),None,0.0);
            let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
            a.db.jset(id,&[("st",json!(initial))]);
            let job = a.db.jg(id).unwrap();
            let calls = std::cell::Cell::new(0);
            let result = tokio::time::timeout(std::time::Duration::from_secs(2),
                stage(&a,&job,"submit",|| {
                    calls.set(calls.get()+1);
                    a.db.jset(id,&[("st",json!(persisted))]);
                    std::future::ready(Err::<(),_>(if limit {
                        X::Lim("fixture quota limit".into())
                    } else {
                        X::Net("fixture connection reset".into())
                    }))
                })).await;
            let expected = if limit { "fixture quota limit" } else { "fixture connection reset" };
            assert!(matches!(&result,Ok(Err(X::Defer(reason))) if reason==expected),"{result:?}");
            assert_eq!(calls.get(),1);
            let observed = a.db.observe_retry(id).unwrap();
            assert_eq!(observed.job.st,persisted);
            assert_eq!(observed.job.d,data);
            let mut deferred = observed.job.clone();
            let delay = deferred_delay(&mut deferred,initial=="submit",false,false);
            let deadline = now().saturating_add(delay);
            a.db.defer_host_retry(&observed,&deferred,deadline,expected).unwrap();
            let waiting = a.db.jg(id).unwrap();
            let submission = initial=="submit" || persisted=="submit";
            assert_eq!(waiting.st,if submission {"submit"} else {"ready"});
            assert_eq!(waiting.d["deferred_checkpoint"],if submission {"submit"} else {"verified"});
            assert_eq!(waiting.d["ap"],true);
            assert_eq!(waiting.d["proof"],data["proof"]);
            assert_eq!(a.db.try_n("select retry_after from job_schedule where job=?",pa![id]).unwrap(),deadline);
            assert_eq!(a.db.try_all("select retry_reason from job_schedule where job=?",pa![id]).unwrap()[0]["retry_reason"],expected);
        }
    }

    #[tokio::test]
    async fn submission_retry_requires_current_checkpoint_and_authorization() {
        let db = crate::db::Db::mem();
        let data = json!({"h":"local","br":"candidate","f0":{},"proof":{"b_exit":0,"fix_commit":"a".repeat(40)}});
        let id = db.jnew("o/r",1,"fix","fixture","","ready","",data.clone(),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        a.db.jset(id,&[("st",json!("gate"))]);
        let job = a.db.jg(id).unwrap();
        assert!(submission_stage_can_defer(&a,&job).unwrap());
        // Changed gate metadata may mean a rebase invalidated the proof.
        let mut changed = data.clone();
        changed["base"] = json!("b".repeat(40));
        a.db.jset(id,&[("d",changed)]);
        assert!(!submission_stage_can_defer(&a,&job).unwrap());
        a.db.jset(id,&[("d",data)]);
        a.db.ks(&format!("kill:{id}"),&json!(true));
        let result = stage(&a,&job,"submit",|| std::future::ready(Err::<(),_>(X::Net("fixture offline".into())))).await;
        assert!(matches!(result,Err(X::Drop(_))));
        a.db.ks(&format!("kill:{id}"),&json!(false));
        let result = stage(&a,&job,"submit",|| std::future::ready(Ok(7))).await;
        assert_eq!(result.unwrap(),7);
        let result = stage(&a,&job,"submit",|| std::future::ready(Err::<(),_>(X::E("terminal failure".into())))).await;
        assert!(matches!(result,Err(X::E(reason)) if reason=="terminal failure"));
        assert_eq!(a.db.try_n("select count(*) from job_schedule where job=? and retry_after>0",pa![id]).unwrap(),0);
    }

    #[tokio::test]
    async fn disabled_worker_defers_reserved_checkout_and_allows_fresh_fallback() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,on_) values('fixture-off',0)", pa![]);
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let mut job = Job::of(json!({"id":42,"kind":"fix","repo":"o/r","st":"ready","d":{"h":"fixture-off"}}));
        assert!(matches!(job_network_probe(&a,&job).await,Err(X::Back(_))));
        job.d["h"] = json!("");
        assert!(matches!(job_network_probe(&a,&job).await,Err(X::Defer(reason)) if reason.contains("identity missing")));
        job.d["h"] = json!("fixture-off");
        for key in ["rp", "rs"] {
            job.d[key] = json!(true);
            assert!(matches!(job_network_probe(&a,&job).await,Err(X::Defer(reason)) if reason.contains("reserved checkout preserved")));
            job.d.as_object_mut().unwrap().remove(key);
        }
        job.d["br"] = json!("candidate");
        job.d["base"] = json!("a".repeat(40));
        assert!(matches!(job_network_probe(&a,&job).await,Err(X::Defer(reason)) if reason.contains("reserved checkout preserved")));
        a.db.ks("kill:42",&json!(true));
        assert!(matches!(job_network_probe(&a,&job).await,Err(X::Drop(_))));
    }

    #[test]
    fn recovery_metadata_compare_and_swap_rejects_stale_and_mutated_checkpoint() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let data = json!({"h":"local","rp":true,"ap":true,"ci_infra_attempts":2});
        let id = db.jnew("o/r",1,"fix","fixture","","ready","",data.clone(),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let mut job = a.db.jg(id).unwrap();
        let mut next = data.clone();
        next.as_object_mut().unwrap().remove("rp");
        a.db.run("update jobs set d=json_set(d,'$.newer',1) where id=?",pa![id]);
        assert!(matches!(persist_recovery_metadata(&a,&mut job,next.clone(),Some("repro")),Err(X::Defer(_))));
        assert_eq!(a.db.jg(id).unwrap().d["newer"],1);
        assert_eq!(job.d,data);
        a.db.jset(id,&[("d",data.clone())]);
        a.db.0.lock().unwrap().execute_batch("create trigger fault after update on jobs begin update jobs set t0=t0+1 where id=new.id; end").unwrap();
        assert!(matches!(persist_recovery_metadata(&a,&mut job,next.clone(),Some("repro")),Err(X::Defer(_))));
        assert_eq!(a.db.jg(id).unwrap().t0,job.t0);
        assert_eq!(a.db.jg(id).unwrap().d,data);
        a.db.run("drop trigger fault",pa![]);
        persist_recovery_metadata(&a,&mut job,next.clone(),Some("repro")).unwrap();
        assert_eq!(job.st,"repro");
        assert_eq!(job.d,next);
        assert_eq!(a.db.jg(id).unwrap().d,next);
    }

    #[tokio::test]
    async fn fresh_worker_checkpoints_stop_before_dispatch_on_failed_writes() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let data = json!({"h":"old","ap":true,"ci_infra_attempts":2});
        let id = db.jnew("o/r",1,"fix","fixture","","ready","",data.clone(),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let mut job = a.db.jg(id).unwrap();
        let mut next = data.clone();
        next["h"] = json!("new");
        for fault in [
            "create trigger fault before update on jobs begin select raise(ignore); end",
            "create trigger fault after update on jobs begin update jobs set why='wrong' where id=new.id; end",
            "create trigger fault after update on jobs begin insert into kv(k,v) values('kill:'||new.id,'true'); end",
        ] {
            a.db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(matches!(persist_worker_checkpoint(&a,&mut job,next.clone(),None),Err(X::Defer(_))));
            assert!(matches!(repro(&a,&mut job).await,Err(X::Defer(_))));
            assert_eq!(job.d,data);
            assert_eq!(job.st,"ready");
            assert_eq!(a.db.jg(id).unwrap().d,data);
            assert_eq!(a.db.jg(id).unwrap().why,"");
            assert!(!cancellation_requested(&a.db,id).unwrap());
            assert_eq!(a.db.try_n("select count(*) from cost",pa![]).unwrap(),0);
            a.db.0.lock().unwrap().execute_batch("drop trigger fault").unwrap();
        }
        persist_worker_checkpoint(&a,&mut job,next.clone(),None).unwrap();
        assert_eq!(a.db.jg(id).unwrap().h(),"new");
        let stale = job.clone();
        persist_worker_checkpoint(&a,&mut job,next.clone(),Some("repro")).unwrap();
        assert_eq!(job.st,"repro");
        let mut stale = stale;
        assert!(matches!(persist_worker_checkpoint(&a,&mut stale,next.clone(),None),Err(X::Defer(_))));
        let mut result = next.clone();
        result["repro"] = json!({"how":"fixture"});
        persist_worker_checkpoint(&a,&mut job,result.clone(),None).unwrap();
        assert_eq!(a.db.jg(id).unwrap().d,result);
    }

    #[tokio::test]
    async fn prepared_transient_failure_releases_lane_without_replaying_stage() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci,on_) values('o/r','true',1)", pa![]);
        let data = json!({"h":"local","br":"candidate","base":"a".repeat(40),
                          "repro":{"how":"fixture"},"ap":true});
        let id = db.jnew("o/r", 1, "fix", "fixture", "", "fix", "", data.clone(), None, 0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let job = a.db.jg(id).unwrap();
        let calls = std::cell::Cell::new(0);
        let result = stage(&a,&job,"fixer",|| {
            calls.set(calls.get()+1);
            std::future::ready(Err::<(),_>(X::Lim("fixture quota".into())))
        }).await;
        assert!(matches!(result,Err(X::Defer(reason)) if reason=="fixture quota"));
        assert_eq!(calls.get(),1);
        let observed = a.db.observe_retry(id).unwrap();
        let mut retry = observed.job.clone();
        let delay = deferred_delay(&mut retry,false,false,false);
        a.db.defer_host_retry(&observed,&retry,now()+delay,"fixture quota").unwrap();
        let saved = a.db.jg(id).unwrap();
        assert_eq!(saved.st,"ready");
        assert_eq!(saved.d["deferred_checkpoint"],"prep");
        assert_eq!(saved.d["rp"],true);
        for key in ["h","br","base","repro","ap"] {
            assert_eq!(saved.d[key],data[key]);
        }
    }

    #[test]
    fn host_failure_preserves_restartable_checkpoint_and_retry_identity() {
        for (state, initial_submit, was_prep, verified, checkpoint) in [
            ("gate", true, false, false, "submit"),
            ("gate", false, false, true, "verified"),
            ("repro", false, true, false, "prep"),
            ("fix", false, false, false, "restart"),
        ] {
            let db = crate::db::Db::mem();
            let mut data = json!({
                "h":"local","br":"candidate","ap":true,"deferred_count":3
            });
            if verified {
                data["f0"] = json!({});
                data["proof"] = json!({"b_exit":0,"fix_commit":"a".repeat(40)});
            }
            let id = db.jnew(
                "o/r", 1, "fix", "fixture", "", "ready", "", data.clone(), None, 0.0,
            );
            let a = std::sync::Arc::new(crate::app::App::new(
                db, std::env::temp_dir(), 1, "x".into(),
            ));
            let worker = a.db.jg(id).unwrap();
            a.db.jset(id, &[("st", json!(state))]);
            let observed = observe_worker_retry(&a, &worker).unwrap();
            let mut retry = observed.job.clone();
            prepare_host_retry(&mut retry, 2, initial_submit, false, was_prep);
            let deadline = now() + host_retry_delay(2);
            a.db.defer_host_retry(&observed, &retry, deadline, "fixture host failure")
                .unwrap();
            let waiting = a.db.jg(id).unwrap();
            assert_eq!(waiting.st, if initial_submit { "submit" } else { "ready" });
            assert_eq!(waiting.d["deferred_checkpoint"], checkpoint);
            assert_eq!(waiting.d["ap"], true);
            assert_eq!(waiting.d["proof"], data["proof"]);
            assert_eq!(waiting.d["ir"], 2);
            assert_eq!(waiting.d["deferred_count"], 3);
            assert_eq!(waiting.d["rs"] == true, verified);
            assert_eq!(waiting.d["rp"] == true, was_prep);
            assert_eq!(waiting.h(), if checkpoint == "restart" { "" } else { "local" });
            assert_eq!(
                a.db.try_n("select retry_after from job_schedule where job=?", pa![id]).unwrap(),
                deadline
            );
            // An ID alone is insufficient to identify the original worker's job.
            a.db.run("update jobs set t0=t0+1 where id=?", pa![id]);
            assert!(observe_worker_retry(&a, &worker).is_err());
            let replacement = a.db.jg(id).unwrap();
            assert!(observe_worker_retry(&a, &replacement).is_ok());
            assert_eq!(replacement.d, waiting.d);
        }
    }

    #[test]
    fn safe_defer_preserves_verified_checkpoint_and_approval() {
        let mut job=Job::of(json!({"id":1,"repo":"o/r","kind":"fix","st":"ci","d":{"h":"local","br":"fix","f0":{},"proof":{"b_exit":0,"fix_commit":"a".repeat(40)}}}));
        assert!(verified_checkpoint(&job));
        assert_eq!(deferred_delay(&mut job,false,false,false),30_000);
        assert_eq!(job.d["rs"],true);
        assert_eq!(job.d["deferred_checkpoint"],"verified");
        assert_eq!(deferred_delay(&mut job,false,true,false),60_000);
        job.d["ap"]=json!(true);
        job.st="gate".into();
        assert_eq!(deferred_delay(&mut job,true,false,false),30_000);
        assert_eq!(job.st,"submit");
        assert_eq!(job.d["ap"],true);
        assert_eq!(job.d["deferred_checkpoint"],"submit");
    }

    #[test]
    fn backoff_resets_only_at_durable_forward_progress() {
        let mut job = Job::of(json!({"id":1,"repo":"o/r","kind":"fix","st":"ci",
            "d":{"h":"local","br":"fix","f0":{},"proof":{"b_exit":0,"fix_commit":"a".repeat(40)}}}));
        assert_eq!(deferred_delay(&mut job,false,false,false),30_000);
        assert_eq!(deferred_delay(&mut job,false,false,false),60_000);
        job.st = "submit".into();
        assert_eq!(deferred_delay(&mut job,true,false,false),30_000);
        job.d["fork_intent"] = json!({});
        assert_eq!(deferred_delay(&mut job,true,false,false),30_000);
        assert_eq!(deferred_delay(&mut job,true,false,false),60_000);
        job.d["fix_push_intent"] = json!({});
        assert_eq!(deferred_delay(&mut job,true,false,false),30_000);
        assert_eq!(deferred_delay(&mut job,true,false,false),60_000);
        job.d["published_sha"] = json!("a".repeat(40));
        assert_eq!(deferred_delay(&mut job,true,false,false),30_000);
        job.d.as_object_mut().unwrap().remove("published_sha");
        assert_eq!(deferred_delay(&mut job,true,false,false),60_000);
        job.d["published_sha"] = json!("a".repeat(40));
        assert_eq!(deferred_delay(&mut job,true,false,false),120_000);
        for _ in 0..10 {
            deferred_delay(&mut job,true,false,false);
        }
        assert_eq!(deferred_delay(&mut job,true,false,false),300_000);
        let mut legacy = Job::of(json!({"kind":"fix","st":"submit","d":{"deferred_count":3}}));
        assert_eq!(deferred_delay(&mut legacy,true,false,false),240_000);
    }

    #[test]
    fn deferred_checkout_blocks_aliases_but_not_other_projects() {
        let db=crate::db::Db::mem();
        db.run("insert into hs(id,ssh,dk,ln,on_) values('one','same',1,2,1),('two','same',1,2,1),('other','other',1,2,1)",pa![]);
        let a=std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"apollo-office".into()));
        let pending=a.db.jnew("o/r",1,"fix","waiting","","ready","",json!({"h":"one","rs":true,"deferred_checkpoint":"verified"}),None,0.0);
        assert!(deferred_checkout_available(&a,"o/r","two",pending));
        assert!(!deferred_checkout_available(&a,"o/r","two",pending+1));
        assert!(deferred_checkout_available(&a,"o/r","other",pending+1));
        assert!(deferred_checkout_available(&a,"o/s","two",pending+1));
    }

    #[test]
    fn unknown_checkout_identity_blocks_admission_until_restored() {
        let db=crate::db::Db::mem();
        db.run("insert into hs(id,ssh,ln,dk,on_) values('local','',2,0,1),('other','remote',2,0,1)",pa![]);
        db.run("insert into rp(full,ci,on_,maxo,maxd) values('o/r','true',1,0,0),('o/s','true',1,0,0)",pa![]);
        let pending=db.jnew("o/r",1,"fix","waiting","","ready","",json!({"h":"other","rs":true,"deferred_checkpoint":"verified"}),None,0.0);
        let candidate=db.jnew("o/r",2,"fix","candidate","","ready","",json!({}),None,0.0);
        let independent=db.jnew("o/s",1,"fix","independent","","ready","",json!({}),None,0.0);
        let a=std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        assert!(deferred_checkout_available(&a,"o/r","local",candidate));
        a.db.run("update hs set ln='invalid' where id='other'",pa![]);
        assert!(!admit(&a,"o/r","local",candidate));
        a.db.run("delete from hs where id='other'",pa![]);
        assert!(!admit(&a,"o/r","local",candidate));
        assert!(a.lk.lock().unwrap().is_empty());
        assert!(a.act.lock().unwrap().is_empty());
        assert_eq!(a.db.n("select count(*) from job_schedule where job=? and admitted_at>0",pa![candidate]),0);
        assert!(admit(&a,"o/s","local",independent));
        a.lk.lock().unwrap().remove(&independent);
        a.act.lock().unwrap().remove("o/s local");

        // Active reservations with an unknown checkout must also block.
        a.db.jset(pending,&[("st",json!("fix"))]);
        a.act.lock().unwrap().insert("o/r other".into());
        a.lk.lock().unwrap().insert(pending);
        assert!(!admit(&a,"o/r","local",candidate));
        assert!(a.lk.lock().unwrap().contains(&pending));
        assert!(!a.lk.lock().unwrap().contains(&candidate));
        assert_eq!(a.db.n("select count(*) from job_schedule where job=? and admitted_at>0",pa![candidate]),0);

        // Recovering a distinct checkout restores admission, without
        // terminating the already active work or changing its receipt.
        a.db.run("insert into hs(id,ssh,ln,dk,on_) values('other','remote',2,0,1)",pa![]);
        assert!(admit(&a,"o/r","local",candidate));
        assert!(a.lk.lock().unwrap().contains(&pending));
        assert!(a.lk.lock().unwrap().contains(&candidate));
    }

    #[test]
    fn recovered_fix_in_ask_mode_needs_owner_approval() {
        let db=crate::db::Db::mem();
        db.run("insert into rp(full,mode) values('o/r','ask')",pa![]);
        let a=std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"apollo-office".into()));
        let mut j=Job::of(json!({"repo":"o/r","kind":"fix","st":"submit","d":{"rs":true}}));
        assert!(needs_owner_approval(&a,&j));
        j.d["ap"]=json!(true);
        assert!(!needs_owner_approval(&a,&j));
        j.d["ap"]=json!(false);
        a.db.run("update rp set mode='auto' where full='o/r'",pa![]);
        assert!(!needs_owner_approval(&a,&j));
    }

    #[test]
    fn hunter_requires_complete_evidence_not_just_a_title() {
        assert!(hunter_findings(&json!({"finds":[]})).unwrap().is_empty());
        assert!(hunter_findings(&Value::Null).is_err());
        assert!(hunter_findings(&json!({"finds":[{"title":"Bug","where":"src/x.rs","desc":"Reproduce"}]})).is_err());
        let valid=json!({"title":"Bug","where":"src/x.rs","desc":"Reproduce","proof":"test failure"});
        assert_eq!(hunter_findings(&json!({"finds":[valid.clone()]})).unwrap().len(),1);
        assert!(hunter_findings(&json!({"finds":[valid.clone(),valid]})).is_err());
    }

    #[test]
    fn review_lane_reservations_fail_closed_and_preserve_existing_work() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ln,on_) values('local',2,1),('other',1,0)", pa![]);
        db.run("insert into rp(full,ci,on_) values('o/a','true',1),('o/b','true',1)", pa![]);
        let first = db.jnew("o/a",1,"review","first","","ready","",json!({}),None,0.0);
        let second = db.jnew("o/b",2,"rebase","second","","ready","",json!({}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));

        assert!(admit(&a,"o/a","local",first));
        assert!(!admit(&a,"o/b","local",second));
        assert!(a.lk.lock().unwrap().contains(&first));
        assert!(!a.lk.lock().unwrap().contains(&second));
        assert_eq!(a.db.n("select count(*) from job_schedule where job=? and admitted_at>0",pa![second]),0);

        a.lk.lock().unwrap().remove(&first);
        a.act.lock().unwrap().remove("o/a local");
        a.db.jset(first,&[("st",json!("done"))]);
        // A malformed inventory must not be interpreted as a free slot.
        a.db.run("update hs set ln='invalid' where id='other'",pa![]);
        assert!(!admit(&a,"o/b","local",second));
        assert!(a.lk.lock().unwrap().is_empty());
        assert!(a.act.lock().unwrap().is_empty());
        a.db.run("update hs set ln=1 where id='other'",pa![]);

        // A silent mutation during receipt persistence invalidates the
        // capacity decision and rolls back both the receipt and mutation.
        a.db.0.lock().unwrap().execute_batch(&format!(
            "create trigger mutate_review_lanes after insert on job_schedule
             when new.job={second} begin update hs set ln=4 where id='local'; end;
             create trigger mutate_review_lanes_update after update of admitted_at on job_schedule
             when new.job={second} begin update hs set ln=4 where id='local'; end;"
        )).unwrap();
        assert!(!admit(&a,"o/b","local",second));
        assert_eq!(a.db.n("select ln from hs where id='local'",pa![]),2);
        assert_eq!(a.db.n("select count(*) from job_schedule where job=? and admitted_at>0",pa![second]),0);
        assert!(a.lk.lock().unwrap().is_empty());
        a.db.run("drop trigger mutate_review_lanes",pa![]);
        a.db.run("drop trigger mutate_review_lanes_update",pa![]);
        assert!(admit(&a,"o/b","local",second));
        assert!(a.lk.lock().unwrap().contains(&second));
    }

    #[tokio::test]
    async fn picker_balances_repositories_without_overriding_manual_p0() {
        let db=crate::db::Db::mem();
        db.run("insert into hs(id,ssh,ln,dk,on_) values('local','',1,0,1),('other','fixture-other',1,0,1)",pa![]);
        // Explicit unlimited PR quotas avoid any GitHub calls. There are
        // no CI holds, no remote workers and no provider invocations.
        db.run("insert into rp(full,ci,on_,maxo,maxd) values('o/a','true',1,0,0),('o/b','true',1,0,0)",pa![]);
        let make=|repo:&str,num:i64,prio:f64| db.jnew(repo,num,"fix","fixture","","ready","",json!({"issue_priority":2}),None,prio);
        let a1=make("o/a",1,0.0);
        let a2=make("o/a",2,0.0);
        let a3=make("o/a",3,0.0);
        let b1=make("o/b",1,99.0);
        let b2=make("o/b",2,99.0);
        let b3=make("o/b",3,99.0);
        let a=std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        // Freeze equivalent effective priorities, independently of clock age.
        for id in [a1,a2,a3,b1,b2,b3] {
            a.db.set_job_schedule(id,Some(2),&[]).unwrap();
        }
        let release=|id:i64,repo:&str| {
            assert!(a.lk.lock().unwrap().remove(&id));
            assert!(a.act.lock().unwrap().remove(&format!("{repo} local")));
            assert!(a.db.n("select admitted_at from job_schedule where job=?",pa![id])>0);
            a.db.jset(id,&[("st",json!("done"))]);
        };

        // A's other active checkout is on a distinct host: A remains
        // eligible but B should receive the next lane at equal priority.
        a.act.lock().unwrap().insert("o/a other".into());
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(b1));
        release(b1,"o/b");
        a.act.lock().unwrap().remove("o/a other");
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(a1));
        release(a1,"o/a");

        // Supply strictly ordered historical receipts instead of assuming
        // consecutive real admissions have distinct millisecond timestamps.
        a.db.run("update job_schedule set admitted_at=10 where job=?",pa![b1]);
        a.db.run("update job_schedule set admitted_at=20 where job=?",pa![a1]);
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(b2));
        release(b2,"o/b");

        // A healthy repository cannot be starved by an ineligible candidate.
        a.db.run("update job_schedule set retry_after=? where job=?",pa![now().saturating_add(3_600_000),a2]);
        a.db.run("update job_schedule set retry_after=? where job=?",pa![now().saturating_add(3_600_000),a3]);
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(b3));
        release(b3,"o/b");
        assert_eq!(pick(&a,"local",false).await,None);
        assert!(a.lk.lock().unwrap().is_empty());
        assert!(a.act.lock().unwrap().is_empty());

        // Restore two candidates and give the more recently served repo P0.
        let b4=a.db.jnew("o/b",4,"fix","fixture","","ready","",json!({"issue_priority":2}),None,0.0);
        a.db.run("update job_schedule set retry_after=0 where job in (?,?)",pa![a2,a3]);
        a.db.run("update job_schedule set admitted_at=1 where job in (?,?,?)",pa![b1,b2,b3]);
        a.db.set_job_schedule(a3,Some(0),&[]).unwrap();
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(a3));
        assert!(!a.lk.lock().unwrap().contains(&b4));
        release(a3,"o/a");
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(b4));
        release(b4,"o/b");
        assert_eq!(pick(&a,"local",false).await.map(|(id, _)| id),Some(a2));
        release(a2,"o/a");
        assert_eq!(pick(&a,"local",false).await,None);
    }

    #[test]
    fn aging_promotes_automatic_fixes_only_and_never_crosses_critical_priority() {
        let at=1+4*86_400_000;
        let mut row=json!({"kind":"fix","st":"ready","t0":1,"d":{"issue_priority":3}});
        assert_eq!(pick_rank(&row,1).2,3);
        assert_eq!(pick_rank(&row,1+86_400_000).2,2);
        assert_eq!(pick_rank(&row,at).2,1);
        row["manual_priority"]=json!(3);
        assert_eq!(pick_rank(&row,at).2,3);
        row["manual_priority"]=Value::Null;
        row["d"]["issue_priority"]=json!(0);
        assert_eq!(pick_rank(&row,at).2,0);
        row["d"]["issue_priority"]=json!(3);
        row["kind"]=json!("hunt");
        assert_eq!(pick_rank(&row,at).2,3);
    }

    #[test]
    fn ready_fixes_precede_new_hunts_and_rebases() {
        let fix = json!({"id":1,"kind":"fix","st":"ready","prio":-0.5,"d":{}});
        let hunt = json!({"id":2,"kind":"hunt","st":"ready","prio":99.0,"d":{}});
        let rebase = json!({"id":3,"kind":"rebase","st":"ready","prio":-1.0,"d":{}});
        let submit = json!({"id":4,"kind":"fix","st":"submit","prio":0.0,"d":{}});
        assert!(pick_rank(&fix, 0) < pick_rank(&hunt, 0));
        assert!(pick_rank(&fix, 0) < pick_rank(&rebase, 0));
        assert!(pick_rank(&submit, 0) < pick_rank(&fix, 0));
    }

    #[cfg(unix)]
    fn run_preflight(
        nvmrc: Option<&str>,
        node_body: &str,
        nvm_resolved: &str,
    ) -> std::process::Output {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "apollo-preflight-{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let bin = root.join("bin");
        let nvm_dir = root.join("nvm");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&nvm_dir).unwrap();
        if let Some(requirement) = nvmrc {
            std::fs::write(root.join(".nvmrc"), requirement).unwrap();
        }
        for (name, body) in [
            ("git", "exit 0"),
            ("node", node_body),
            ("nvm", "printf '%s\n' \"$NVM_RESOLVED\""),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(path, permissions).unwrap();
        }
        let output = std::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(ENV_PREFLIGHT)
            .current_dir(&root)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("NVM_DIR", &nvm_dir)
            .env("NVM_RESOLVED", nvm_resolved)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(root);
        output
    }

    #[cfg(unix)]
    #[test]
    fn environment_preflight_resolves_node_requirements_without_breaking_other_repositories() {
        let no_nvmrc = run_preflight(None, "echo broken-node >&2; exit 9", "");
        assert!(
            no_nvmrc.status.success(),
            "{}",
            String::from_utf8_lossy(&no_nvmrc.stdout)
        );

        let pinned = run_preflight(
            Some("v20.1.0 # keep the major stable\n"),
            "printf 'v20.19.0\n'",
            "",
        );
        assert!(
            pinned.status.success(),
            "{}",
            String::from_utf8_lossy(&pinned.stdout)
        );

        let alias = run_preflight(Some("lts/argon\n"), "printf 'v20.19.0\n'", "v20.20.0");
        assert!(
            alias.status.success(),
            "{}",
            String::from_utf8_lossy(&alias.stdout)
        );

        let unresolved = run_preflight(Some("lts/unknown\n"), "printf 'v20.19.0\n'", "N/A");
        assert!(!unresolved.status.success());
        assert!(
            String::from_utf8_lossy(&unresolved.stdout).contains("unsupported .nvmrc requirement")
        );

        let broken = run_preflight(Some("20\n"), "echo node failed >&2; exit 7", "");
        assert!(!broken.status.success());
        assert!(String::from_utf8_lossy(&broken.stdout).contains("node failed to run: node failed"));

        let mismatch = run_preflight(Some("24\n"), "printf 'v20.19.0\n'", "");
        assert!(!mismatch.status.success());
        assert!(String::from_utf8_lossy(&mismatch.stdout).contains("node incompatible"));
    }

    #[test]
    fn mergecheck_retry_preserves_head_sha_and_negative_ci_evidence() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let data = json!({"expected_head":head, "proof":{"fix_commit":null}});
        let kind = "mergecheck";
        let command = "node --test";
        let output = "not ok 1\n# fail 1";
        let first = ci_evidence(kind, &data, command, 1, output, false);
        let retry = ci_evidence(kind, &data, command, 1, output, true);
        assert_eq!(first["candidate"], json!(head));
        assert_eq!(retry["candidate"], json!(head));
        assert_eq!(retry["exit"], 1);
        assert_eq!(retry["command"], command);
        assert_eq!(retry["rerun"], true);
        let tail = retry["output_tail"].as_str().unwrap();
        assert!(tail.contains("# fail 1"));
    }

    #[test]
    fn dropped_ci_records_exit_command_candidate_and_redacted_output() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let data = json!({"ci_evidence":{
            "command":"cargo test",
            "exit":7,
            "candidate":head,
            "rerun":true,
            "output_tail":"failed with token=secret-value"
        }});
        let failure = failure_details("ci", "builder-1", &data, "CI failed: authorization=Bearer hidden", 1234);
        assert_eq!(failure["stage"], "ci");
        assert_eq!(failure["exit_code"], 7);
        assert_eq!(failure["command"], "cargo test");
        assert_eq!(failure["candidate"], head);
        assert_eq!(failure["rerun"], true);
        assert_eq!(failure["host"], "builder-1");
        assert!(failure["message"].as_str().unwrap().contains("[credencial ocultada]"));
        assert!(failure["output"].as_str().unwrap().contains("[credencial ocultada]"));
        assert!(!failure.to_string().contains("secret-value"));
        assert!(!failure.to_string().contains("hidden"));
    }

    #[test]
    fn own_fix_ci_evidence_keeps_its_fix_commit_and_green_retry_sha() {
        let fix = "fedcba9876543210fedcba9876543210fedcba98";
        let data = json!({"expected_head":null,"proof":{"fix_commit":fix}});
        let kind = "fix";
        let first = ci_evidence(kind, &data, "", 1, "", false);
        let retry = ci_evidence(kind, &data, "", 0, "", true);
        assert_eq!(first["candidate"], json!(fix));
        assert_eq!(retry["candidate"], json!(fix));
        assert_eq!(retry["exit"], 0);
        assert_eq!(retry["rerun"], true);
        assert!(first.get("rerun").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_ci_releases_build_capacity() {
        let (a, id, root, repo) = staged_fixture();
        a.db.run("update rp set ci='sleep 30' where full='o/r'", pa![]);
        let mut job = a.db.jg(id).unwrap();
        job.d["f0"] = json!({});
        job.d["proof"] = json!({"b_exit":0,"fix_commit":head_sha(&repo)});
        a.db.jd(&job);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), ci(&a, &mut job))
                .await
                .is_err()
        );
        assert_eq!(a.sem.lock().unwrap().get("local").copied(), Some(0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn setup_transport_errors_are_not_inferred_from_script_stdout() {
        let lost_worker = Out {
            c: 125,
            o: String::new(),
            e: "docker: No such container".into(),
        };
        let failed_script = Out {
            c: 1,
            o: "test reported No such container".into(),
            e: String::new(),
        };
        let cannot_spawn = Out {
            c: -1,
            o: String::new(),
            e: "cannot spawn worker process".into(),
        };
        let ssh_reset = Out {
            c: 255,
            o: String::new(),
            e: "ssh: Connection reset by peer".into(),
        };
        let stdout_only = Out {
            c: 1,
            o: "Connection reset by peer".into(),
            e: String::new(),
        };
        assert!(setup_transport_error(&lost_worker));
        assert!(!setup_transport_error(&failed_script));
        assert!(setup_transport_error(&cannot_spawn));
        assert!(setup_transport_error(&ssh_reset));
        assert!(!setup_transport_error(&stdout_only));
    }

    #[test]
    fn preflight_host_failures_are_not_missing_tool_failures() {
        let unreachable = Out {
            c: 255,
            o: String::new(),
            e: "ssh: connect to host failed".into(),
        };
        let missing = Out {
            c: 127,
            o: String::new(),
            e: "Falta: node".into(),
        };
        let absent = Out {
            c: -1,
            o: String::new(),
            e: "machine local is gone".into(),
        };
        assert!(preflight_host_error(&unreachable));
        assert!(preflight_host_error(&absent));
        assert!(!preflight_host_error(&missing));
    }

    #[tokio::test]
    async fn a_blocked_hunt_cannot_be_admitted_and_active_hunts_do_not_overlap() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,hunt,ci) values('o/r',1,'true')", pa![]);
        let first = db.jnew(
            "o/r",
            0,
            "hunt",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            99.0,
        );
        let second = db.jnew(
            "o/r",
            0,
            "hunt",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            99.0,
        );
        let fix = db.jnew(
            "o/r",
            1,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        db.run(
            "insert into hs(id,ln,dk,on_) values('worker1',1,0,1),('worker2',1,0,1)",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-admit-hunt-tests"),
            1,
            "apollo-office".into(),
        ));
        assert!(admit(&a, "o/r", "worker1", first));
        assert!(!admit(&a, "o/r", "worker2", second));
        // Regression: a fix must not touch the checkout of an active Hunter.
        assert!(!admit(&a, "o/r", "worker2", fix));
        a.act.lock().unwrap().clear();
        a.lk.lock().unwrap().clear();
        // Preserve the reverse-order protection (Hunter after an active fix).
        assert!(admit(&a, "o/r", "worker1", fix));
        assert!(!admit(&a, "o/r", "worker2", first));
        a.act.lock().unwrap().clear();
        a.lk.lock().unwrap().clear();
        for _ in 0..3 {
            crate::hunt_health::fail(&a, "o/r", "setup", 1);
        }
        assert!(!admit(&a, "o/r", "worker1", first));
        assert!(admit(&a, "o/r", "worker1", fix));
        assert_eq!(a.db.jg(first).unwrap().st, "ready");
    }

    #[tokio::test]
    async fn unblocked_ready_hunt_cannot_exceed_the_active_hunter_cap() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,hunt,ci) values('o/blocked',1,'true'),('o/healthy',1,'true')", pa![]);
        db.ks("set", &json!({"hunters": 1}));
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        let blocked_id = db.jnew(
            "o/blocked",
            0,
            "hunt",
            "blocked",
            "",
            "ready",
            "",
            json!({}),
            None,
            99.0,
        );
        let healthy_id = db.jnew(
            "o/healthy",
            0,
            "hunt",
            "healthy",
            "",
            "ready",
            "",
            json!({}),
            None,
            99.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-hunt-cap-admission-test"),
            1,
            "apollo-office".into(),
        ));
        for _ in 0..3 {
            crate::hunt_health::fail(&a, "o/blocked", "setup", 1);
        }
        assert!(!admit(&a, "o/blocked", "local", blocked_id));
        assert!(admit(&a, "o/healthy", "local", healthy_id));
        crate::hunt_health::reset(&a, "o/blocked").unwrap();
        assert!(!admit(&a, "o/blocked", "local", blocked_id));
        a.act.lock().unwrap().clear();
        a.lk.lock().unwrap().clear();
        assert!(admit(&a, "o/blocked", "local", blocked_id));
        assert!(!admit(&a, "o/healthy", "local", healthy_id));
    }

    #[tokio::test]
    async fn forecast_deferral_preserves_priority_admission_and_resumes_background() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,hunt,ci) values('o/hunt',1,'true'),('o/opt',0,'true'),('o/fix',0,'true')", pa![]);
        db.run("insert into hs(id,ln,dk,on_) values('local',3,0,1)", pa![]);
        db.ks(
            "set",
            &json!({"md":{"hunter":"codex:","fixer":"codex:"},"codex_forecast_deferral":true}),
        );
        let hunt = db.jnew(
            "o/hunt",
            0,
            "hunt",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            99.0,
        );
        let opt = db.jnew(
            "o/opt",
            1,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({"opt":true}),
            None,
            0.0,
        );
        let fix = db.jnew(
            "o/fix",
            1,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let t = now();
        *a.codex_usage.lock().unwrap() = json!({
            "status":"ok","updated_at":t,
            "weekly":{"remaining":60.0,"resets_at":t/1000+86400},
            "weekly_forecast":{"status":"at_risk","estimated":true,
                "method":"recent_24h","observed_hours":4.0,
                "projected_exhaust_at":t/1000+7200}
        });
        assert!(!admit(&a, "o/hunt", "local", hunt));
        assert!(!admit(&a, "o/opt", "local", opt));
        assert!(a.lk.lock().unwrap().is_empty());
        assert!(a.act.lock().unwrap().is_empty());
        assert!(admit(&a, "o/fix", "local", fix));
        assert!(!admit(&a, "o/hunt", "local", hunt));
        assert!(!admit(&a, "o/opt", "local", opt));
        assert_eq!(a.db.jg(hunt).unwrap().st, "ready");
        assert_eq!(a.db.jg(opt).unwrap().st, "ready");
        assert!(a.lk.lock().unwrap().contains(&fix));
        a.codex_usage.lock().unwrap()["weekly_forecast"]["status"] = json!("on_track");
        assert!(admit(&a, "o/opt", "local", opt));
        assert!(admit(&a, "o/hunt", "local", hunt));
        assert_eq!(a.lk.lock().unwrap().len(), 3);
        assert!(a.lk.lock().unwrap().contains(&fix));
    }

    #[tokio::test]
    async fn queued_hunt_rechecks_repository_policy_at_admission() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,hunt,ci) values('o/r',1,'true')",
            pa![],
        );
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        let id = db.jnew("o/r", 0, "hunt", "fixture", "", "ready", "", json!({}), None, 99.0);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        for (revoke, restore) in [
            ("update rp set on_=0", "update rp set on_=1"),
            ("update rp set hunt=0", "update rp set hunt=1"),
            ("update rp set ci=' '", "update rp set ci='true'"),
        ] {
            a.db.run(revoke, pa![]);
            assert!(!admit(&a, "o/r", "local", id));
            assert!(a.lk.lock().unwrap().is_empty());
            assert!(a.act.lock().unwrap().is_empty());
            a.db.run(restore, pa![]);
        }
        assert!(admit(&a, "o/r", "local", id));
    }

    #[tokio::test]
    async fn concurrent_creation_does_not_duplicate_hunts() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        db.run(
            "insert into rp(full,ci,hunt,on_) values('o/r','true',1,1)",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-create-hunt-tests"),
            1,
            "apollo-office".into(),
        ));
        let a1 = a.clone();
        let a2 = a.clone();
        let first = std::thread::spawn(move || mk_hunt(&a1));
        let second = std::thread::spawn(move || mk_hunt(&a2));
        let results = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(results.into_iter().filter(|created| *created).count(), 1);
        assert_eq!(
            a.db.n(
                "select count(*) from jobs where kind='hunt' and repo='o/r'",
                pa![]
            ),
            1
        );
    }

    #[tokio::test]
    async fn blocked_ready_hunt_does_not_starve_a_healthy_repository() {
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"hunters": 1}));
        db.run("insert into hs(id,ln,dk,on_) values('local',1,0,1)", pa![]);
        db.run(
            "insert into rp(full,ci,hunt,on_) values('o/blocked','true',1,1),('o/healthy','true',1,1)",
            pa![],
        );
        db.jnew(
            "o/blocked",
            0,
            "hunt",
            "waiting",
            "",
            "ready",
            "",
            json!({}),
            None,
            99.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-blocked-hunt-capacity-test"),
            1,
            "apollo-office".into(),
        ));
        for _ in 0..3 {
            crate::hunt_health::fail(&a, "o/blocked", "setup", 1);
        }
        assert!(crate::hunt_health::blocked(&a, "o/blocked"));
        assert!(
            mk_hunt(&a),
            "a blocked ready hunt must not occupy the only lane"
        );
        assert_eq!(
            a.db.n(
                "select count(*) from jobs where kind='hunt' and repo='o/healthy'",
                pa![]
            ),
            1
        );
        assert!(!mk_hunt(&a), "the healthy hunt must still use its lane");
        crate::hunt_health::success(&a, "o/blocked");
        assert!(!mk_hunt(&a), "unblocked hunts count toward capacity again");
    }

    #[tokio::test]
    async fn policy_ineligible_ready_hunts_do_not_starve_other_repositories() {
        for (revoke, restore) in [
            ("update rp set hunt=0 where full='o/blocked'", "update rp set hunt=1 where full='o/blocked'"),
            ("update rp set on_=0 where full='o/blocked'", "update rp set on_=1 where full='o/blocked'"),
            ("update rp set ci=' ' where full='o/blocked'", "update rp set ci='true' where full='o/blocked'"),
        ] {
            let db = crate::db::Db::mem();
            db.ks("set", &json!({"hunters": 1}));
            db.run("insert into hs(id,ln,dk,on_) values('local',1,0,1)", pa![]);
            db.run(
                "insert into rp(full,ci,hunt,on_) values('o/blocked','true',1,1),('o/healthy','true',1,1)",
                pa![],
            );
            let a = std::sync::Arc::new(crate::app::App::new(
                db,
                std::env::temp_dir(),
                1,
                "apollo-office".into(),
            ));
            let id = a.db.jnew(
                "o/blocked",
                0,
                "hunt",
                "waiting",
                "",
                "ready",
                "",
                json!({}),
                None,
                99.0,
            );
            assert!(!mk_hunt(&a));
            a.db.run(revoke, pa![]);
            // A reserved lane still occupies capacity, even after revocation.
            a.lk.lock().unwrap().insert(id);
            assert!(!mk_hunt(&a));
            a.lk.lock().unwrap().remove(&id);
            assert!(mk_hunt(&a));
            assert!(!mk_hunt(&a));
            assert_eq!(
                a.db.n("select count(*) from jobs where kind='hunt' and repo='o/healthy'", pa![]),
                1
            );
            assert_eq!(
                a.db.n("select count(*) from jobs where kind='hunt' and repo='o/blocked' and st='ready'", pa![]),
                1
            );
            a.db.run(restore, pa![]);
            assert!(!mk_hunt(&a));
        }
    }

    #[test]
    fn hunter_revocation_is_terminal_but_database_failure_is_retryable() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,hunt,ci) values('o/r',1,'true')", pa![]);
        let first = db.jnew("o/r",0,"hunt","first","","hunt","",json!({}),None,0.0);
        let second = db.jnew("o/r",0,"hunt","second","","hunt","",json!({}),None,0.0);
        let third = db.jnew("o/r",0,"hunt","third","","hunt","",json!({}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let data = json!({"title":"Bug","body":"reproduction","hunt":{"where":"src/lib.rs","proof":"failed test"}});
        let mut j1 = a.db.jg(first).unwrap();
        let mut j2 = a.db.jg(second).unwrap();
        let mut j3 = a.db.jg(third).unwrap();
        assert_eq!(persist_hunter_result(&a,&mut j1,Some(&data)).unwrap(),1);
        assert_eq!(persist_hunter_result(&a,&mut j2,Some(&data)).unwrap(),0);
        a.db.run("update rp set hunt=0 where full='o/r'", pa![]);
        assert!(matches!(persist_hunter_result(&a,&mut j3,Some(&data)),Err(X::Drop(_))));
        assert_eq!(a.db.try_n("select count(*) from jobs where kind='fix'",pa![]).unwrap(),1);
        a.db.run("drop table rp", pa![]);
        assert!(matches!(persist_hunter_result(&a,&mut j3,Some(&data)),Err(X::Defer(_))));
    }

    #[tokio::test]
    async fn idle_cache_cleanup_blocks_admission_and_releases_on_drop() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci) values('o/r','true')", pa![]);
        db.run(
            "insert into hs(id,ln,dk,on_) values('worker1',1,1,1)",
            pa![],
        );
        let id = db.jnew(
            "o/r",
            0,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-idle-npm-guard-test"),
            1,
            "apollo-office".into(),
        ));
        a.lv.lock().unwrap().o.man = true;
        assert!(!admit(&a, "o/r", "worker1", id));
        assert!(!mk_hunt(&a));
        assert!(a.act.lock().unwrap().is_empty());
        assert!(a.lk.lock().unwrap().is_empty());
        a.lv.lock().unwrap().o.man = false;
        for role in ["repro", "fixer", "submit"] {
            a.lv.lock().unwrap().w.get_mut(role).unwrap().hold = true;
            assert!(!admit(&a, "o/r", "worker1", id));
            a.lv.lock().unwrap().w.get_mut(role).unwrap().hold = false;
        }
        a.lv.lock().unwrap().w.get_mut("hunter").unwrap().hold = true;
        assert!(!mk_hunt(&a));
        a.lv.lock().unwrap().w.get_mut("hunter").unwrap().hold = false;
        let reservation = IdleCacheGuard::claim(&a, "worker1").unwrap();
        assert!(IdleCacheGuard::claim(&a, "worker1").is_none());
        assert!(!admit(&a, "o/r", "worker1", id));
        std::mem::drop(reservation);
        assert!(admit(&a, "o/r", "worker1", id));
        assert!(IdleCacheGuard::claim(&a, "worker1").is_none());
    }

    #[test]
    fn cache_maintenance_serializes_aliases_of_the_same_docker_target() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci) values('o/r','true')", pa![]);
        db.run(
            "insert into hs(id,ssh,ln,dk,on_) values('alias-a','worker@example',1,1,1)",
            pa![],
        );
        db.run(
            "insert into hs(id,ssh,ln,dk,on_) values('alias-b','worker@example',1,1,1)",
            pa![],
        );
        let id = db.jnew(
            "o/r",
            0,
            "fix",
            "same daemon",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-cache-alias-test"),
            1,
            "apollo-office".into(),
        ));
        let reservation = IdleCacheGuard::claim(&a, "alias-a").unwrap();
        assert!(IdleCacheGuard::claim(&a, "alias-b").is_none());
        assert!(!admit(&a, "o/r", "alias-b", id));
        std::mem::drop(reservation);
        assert!(admit(&a, "o/r", "alias-b", id));
        assert!(IdleCacheGuard::claim(&a, "alias-a").is_none());
    }

    #[test]
    fn host_snapshot_reservation_rejects_a_changed_docker_target() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,ln,dk,on_) values('worker','first@example',1,1,1)",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-host-snapshot-test"),
            1,
            "apollo-office".into(),
        ));
        let first = crate::sh::ho(&a, "worker").unwrap();
        a.host_ens
            .lock()
            .unwrap()
            .insert(first.id.clone(), first.clone());
        assert!(docker_host_ensured(&a, &first));
        let reservation = IdleCacheGuard::claim_configured(&a, &first).unwrap();
        std::mem::drop(reservation);

        a.db.run(
            "update hs set ssh='second@example' where id='worker'",
            pa![],
        );
        assert!(IdleCacheGuard::claim_configured(&a, &first).is_none());
        assert!(!docker_host_ensured(&a, &first));
        assert!(a.cache_maintenance.lock().unwrap().is_empty());

        let second = crate::sh::ho(&a, "worker").unwrap();
        assert!(!docker_host_ensured(&a, &second));
        a.host_ens
            .lock()
            .unwrap()
            .insert(second.id.clone(), second.clone());
        assert!(docker_host_ensured(&a, &second));
        assert!(IdleCacheGuard::claim_configured(&a, &second).is_some());
    }

    #[test]
    fn docker_readiness_is_not_published_without_exact_persistence() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,ln,dk,on_) values('docker','',1,1,1)",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-host-readiness-test"),
            1,
            "apollo-office".into(),
        ));
        let expected = crate::sh::ho(&a, "docker").unwrap();

        a.db.0.lock().unwrap().execute_batch(
            "create trigger ignore_docker_readiness before insert on kv when new.k='up:docker'
             begin select raise(ignore); end;",
        ).unwrap();
        assert!(!record_docker_host_ensured(&a, &expected));
        assert!(!docker_host_ensured(&a, &expected));
        assert!(a.host_ens.lock().unwrap().is_empty());
        a.db.0.lock().unwrap().execute_batch("drop trigger ignore_docker_readiness").unwrap();

        a.db.0.lock().unwrap().execute_batch(
            "create trigger mutate_docker_readiness after insert on kv when new.k='up:docker'
             begin update kv set v='false' where k='up:docker'; end;",
        ).unwrap();
        assert!(!record_docker_host_ensured(&a, &expected));
        assert!(!docker_host_ensured(&a, &expected));
        assert!(a.host_ens.lock().unwrap().is_empty());
        a.db.0.lock().unwrap().execute_batch("drop trigger mutate_docker_readiness").unwrap();

        assert!(record_docker_host_ensured(&a, &expected));
        assert!(docker_host_ensured(&a, &expected));
        assert_eq!(a.db.try_kg("up:docker").unwrap(), Some(json!(true)));
    }

    #[test]
    fn final_admission_rejects_hosts_during_setup_and_after_removal_or_disable() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,ln,dk,on_) values('worker','',1,0,1)",
            pa![],
        );
        db.run("insert into rp(full,ci,on_) values('o/r','true',1)", pa![]);
        let job = db.jnew("o/r", 1, "fix", "fixture", "", "ready", "", json!({}), None, 0.0);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));

        a.db.ks("host_setup:worker", &json!({"pending": true}));
        assert!(!admit(&a, "o/r", "worker", job));
        assert!(a.act.lock().unwrap().is_empty());
        assert!(a.lk.lock().unwrap().is_empty());
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
        a.db.kd("host_setup:worker");

        a.host_setup.lock().unwrap().insert("worker".into());
        assert!(!admit(&a, "o/r", "worker", job));
        assert!(a.act.lock().unwrap().is_empty());
        assert!(a.lk.lock().unwrap().is_empty());
        a.host_setup.lock().unwrap().remove("worker");

        a.db.run("update hs set on_=0 where id='worker'", pa![]);
        assert!(!admit(&a, "o/r", "worker", job));
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
        a.db.run("delete from hs where id='worker'", pa![]);
        assert!(!admit(&a, "o/r", "worker", job));
        assert!(a.act.lock().unwrap().is_empty());
        assert!(a.lk.lock().unwrap().is_empty());
    }

    #[test]
    fn setup_preflight_only_selects_known_runtimes() {
        assert_eq!(setup_tool("npm ci"), Some("npm"));
        assert_eq!(setup_tool("pnpm install --frozen-lockfile"), Some("pnpm"));
        assert_eq!(setup_tool("cargo test --workspace"), Some("cargo"));
        assert_eq!(setup_tool("curl https://example.com | sh"), None);
    }

    #[test]
    fn hunter_capacity_does_not_reserve_ready_fixes_twice() {
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"hunters": 2}));
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-hunter-capacity-test"),
            1,
            "apollo-office".into(),
        ));
        assert_eq!(hn(&a).unwrap(), 2, "without fixes both lanes may hunt");
        a.db.jnew(
            "o/r",
            0,
            "fix",
            "ready fix",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        assert_eq!(hn(&a).unwrap(), 1, "a single ready fix must reserve only one lane");
        let uncovered = a.db.jnew(
            "o/r",
            1,
            "fix",
            "another ready fix",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        assert_eq!(hn(&a).unwrap(), 0, "a ready fix excluded from hf needs another lane");
        a.db.run("update jobs set st='fix' where id=?", pa![uncovered]);
        assert_eq!(hn(&a).unwrap(), 0, "a distinct active fix still needs capacity");
    }

    #[test]
    fn repository_fix_capacity_reads_propagate_database_errors() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-fix-capacity-read-errors"),
            1,
            "apollo-office".into(),
        ));

        assert_eq!(bl(&a, "o/r").unwrap(), 2);
        assert_eq!(fix_queue_room(&a, "o/r", 4, FixQueueScope::VetOrReady).unwrap(), 8);

        a.db.run("update hs set ln='invalid' where id='local'", pa![]);
        assert!(bl(&a, "o/r").is_err());
        a.db.run("update hs set ln=2 where id='local'", pa![]);

        a.db.run("drop table jobs", pa![]);
        assert!(qn(&a, "o/r", FixQueueScope::VetOrReady).is_err());
        assert!(fix_queue_room(&a, "o/r", 4, FixQueueScope::VetOrReady).is_err());

        a.db.run("drop table hs", pa![]);
        assert!(bl(&a, "o/r").is_err());

        let held_db = crate::db::Db::mem();
        held_db.ks("set", &json!({"hunters": 2}));
        held_db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        held_db.run(
            "insert into rp(full,ci,on_,hunt) values('o/r','cargo test',1,1)",
            pa![],
        );
        let held_app = std::sync::Arc::new(crate::app::App::new(
            held_db,
            std::path::PathBuf::from("/tmp/apollo-hunter-lane-read-error"),
            1,
            "apollo-office".into(),
        ));
        held_app.db.run(
            "insert into kv(k,v) values('cired:o/r','{')",
            pa![],
        );
        assert_eq!(hn(&held_app).unwrap(), 2);
        assert!(!mk_hunt(&held_app));
        assert_eq!(
            held_app
                .db
                .n("select count(*) from jobs where kind='hunt'", pa![]),
            0
        );
    }

    #[test]
    fn hunter_and_fix_admission_reject_invalid_host_inventory() {
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"hunters": 2}));
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        db.run("insert into rp(full,ci,on_,hunt) values('o/r','true',1,1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        assert_eq!(hn(&a).unwrap(), 2);
        a.db.run("update hs set ln='invalid' where id='local'", pa![]);
        assert!(hn(&a).is_err());
        assert!(!mk_hunt(&a));
        assert_eq!(a.db.n("select count(*) from jobs", pa![]), 0);
        a.db.run("alter table hs rename to fixture_hosts", pa![]);
        assert!(hn(&a).is_err());
        assert!(!mk_hunt(&a));
        a.db.run("alter table fixture_hosts rename to hs", pa![]);
        let hunt = a.db.jnew("o/r", 0, "hunt", "hunt", "", "ready", "", json!({}), None, 0.0);
        let fix = a.db.jnew("o/r", 1, "fix", "fix", "", "ready", "", json!({}), None, 0.0);
        assert!(!admit(&a, "o/r", "local", hunt));
        assert!(!admit(&a, "o/r", "local", fix));
        assert!(a.act.lock().unwrap().is_empty());
        assert!(a.lk.lock().unwrap().is_empty());
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
        a.db.run("update hs set ln=2 where id='local'", pa![]);
        assert!(hn(&a).is_ok());
        assert!(admit(&a, "o/r", "local", fix));
    }

    #[tokio::test]
    async fn hunter_result_reconciliation_needs_no_worker_and_preserves_retry_and_cancellation() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci,on_,hunt) values('o/r','true',1,1)",pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let make = |state: &str| a.db.jnew("o/r",0,"hunt","fixture","",state,"",json!({"h":"missing-host","hunter_result":1}),None,0.0);
        let due=make("ready");
        let orphan=make("hunt");
        let assigned=make("hunt");
        let deferred=make("ready");
        let cancelled=make("ready");
        let invalid=make("ready");
        a.db.jset(invalid,&[("d",json!({"hunter_result":2}))]);
        a.lk.lock().unwrap().insert(assigned);
        a.db.run("insert into job_schedule(job,retry_after) values(?,?)",pa![deferred,now().saturating_add(60_000)]);
        a.db.try_ks(&format!("kill:{cancelled}"),&json!(true)).unwrap();
        a.db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_result_completion before update of st on jobs when old.id={due} and new.st='done' begin select raise(ignore); end"
        )).unwrap();
        // One failed row must not stop another committed result.
        assert_eq!(settle_hunter_results(&a).unwrap(),1);
        assert_eq!(a.db.jg(orphan).unwrap().st,"done");
        assert_eq!(a.db.jg(due).unwrap().st,"ready");
        a.db.0.lock().unwrap().execute_batch("drop trigger ignore_result_completion").unwrap();
        assert_eq!(settle_hunter_results(&a).unwrap(),1);
        assert_eq!(a.db.jg(due).unwrap().why,"1 bug(s) found");
        assert_eq!(a.db.jg(due).unwrap().h(),"missing-host");
        assert_eq!(a.db.jg(assigned).unwrap().st,"hunt");
        assert_eq!(a.db.jg(deferred).unwrap().st,"ready");
        assert_eq!(a.db.jg(cancelled).unwrap().st,"ready");
        assert_eq!(a.db.jg(invalid).unwrap().st,"ready");
        assert_eq!(settle_queued_cancellations(&a).unwrap(),1);
        assert_eq!(a.db.jg(cancelled).unwrap().st,"drop");
        // Even when a worker becomes available, committed receipts are not
        // dispatched to it. Only the reconciliation pass can settle them.
        a.db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)",pa![]);
        a.lk.lock().unwrap().remove(&assigned);
        a.db.run("update job_schedule set retry_after=0 where job=?",pa![deferred]);
        assert_eq!(pick(&a,"local",true).await,None);
        assert_eq!(settle_hunter_results(&a).unwrap(),2);
        assert_eq!(settle_hunter_results(&a).unwrap(),0);
        assert!(a.lk.lock().unwrap().is_empty());
        assert!(a.act.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn hunter_result_and_finding_commit_together_and_recover_without_provider() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci,on_,hunt) values('o/r','true',1,1)",pa![]);
        let id = db.jnew("o/r",0,"hunt","fixture","","hunt","",json!({"h":"unavailable-original-host"}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let mut j = a.db.jg(id).unwrap();
        let data = json!({"title":"Bug","body":"reproduction","hunt":{"where":"src/lib.rs","proof":"failed test"}});
        for trigger in [
            "create trigger corrupt_result before update of d on jobs when old.kind='hunt' begin select raise(ignore); end",
            "create trigger corrupt_result after update of d on jobs when old.kind='hunt' begin update jobs set st='drop' where kind='fix'; end",
        ] {
            a.db.0.lock().unwrap().execute_batch(trigger).unwrap();
            assert!(persist_hunter_result_tx(&a,&mut j,Some(&data)).is_err());
            assert_eq!(a.db.try_n("select count(*) from jobs where kind='fix'",pa![]).unwrap(),0);
            assert!(hunter_result_count(&a.db.jg(id).unwrap()).unwrap().is_none());
            assert!(hunter_result_count(&j).unwrap().is_none());
            a.db.0.lock().unwrap().execute_batch("drop trigger corrupt_result").unwrap();
        }
        assert_eq!(persist_hunter_result_tx(&a,&mut j,Some(&data)).unwrap(),Some(1));
        assert_eq!(hunter_result_count(&j).unwrap(),Some(1));
        assert_eq!(a.db.try_n("select count(*) from jobs where kind='fix' and st='vet'",pa![]).unwrap(),1);
        a.db.0.lock().unwrap().execute_batch("create trigger ignore_finish before update of st on jobs when new.st='done' begin select raise(ignore); end").unwrap();
        assert!(finish_hunter_tx(&a,&j,1).is_err());
        a.db.0.lock().unwrap().execute_batch("drop trigger ignore_finish").unwrap();
        recover(&a).unwrap();
        assert_eq!(a.db.jg(id).unwrap().st,"ready");
        // No host configuration or provider fixture exists. Recovery must
        // finish from the receipt, not enter prep or call an external model.
        go(&a,id,"different-host").await;
        let done = a.db.jg(id).unwrap();
        assert_eq!(done.st,"done");
        assert_eq!(done.why,"1 bug(s) found");
        assert_eq!(done.h(),"unavailable-original-host");
        assert_eq!(a.db.try_n("select count(*) from jobs where kind='fix'",pa![]).unwrap(),1);
    }

    #[test]
    fn hunter_completion_requires_exact_receipt_before_cleanup() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r",0,"hunt","fixture","","hunt","",json!({"h":"local"}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let job = a.db.jg(id).unwrap();
        for trigger in [
            "create trigger corrupt_finish before update of st on jobs when new.st='done' begin select raise(ignore); end",
            "create trigger corrupt_finish after update of st on jobs when new.st='done' begin update jobs set why='wrong' where id=new.id; end",
            "create trigger corrupt_finish after update of st on jobs when new.st='done' begin update jobs set d='{}' where id=new.id; end",
            "create trigger corrupt_finish after update of st on jobs when new.st='done' begin insert or replace into kv(k,v) values('kill:'||new.id,'true'); end",
        ] {
            a.db.0.lock().unwrap().execute_batch(trigger).unwrap();
            assert!(finish_hunter_tx(&a,&job,1).is_err());
            let retained=a.db.jg(id).unwrap();
            assert_eq!(retained.st,"hunt");
            assert_eq!(retained.why,job.why);
            assert_eq!(retained.d,job.d);
            assert!(!cancellation_requested(&a.db,id).unwrap());
            a.db.0.lock().unwrap().execute_batch("drop trigger corrupt_finish").unwrap();
        }
        a.db.jset(id,&[("d",json!({"changed":true}))]);
        assert!(finish_hunter_tx(&a,&job,1).is_err());
        a.db.jset(id,&[("d",job.d.clone())]);
        a.db.try_ks(&format!("kill:{id}"),&json!(true)).unwrap();
        assert!(!finish_hunter_tx(&a,&job,1).unwrap());
        a.db.try_kd(&format!("kill:{id}")).unwrap();
        assert!(finish_hunter_tx(&a,&job,2).is_err());
        assert!(finish_hunter_tx(&a,&job,1).unwrap());
        let done=a.db.jg(id).unwrap();
        assert_eq!(done.st,"done");
        assert_eq!(done.why,"1 bug(s) found");
        assert_eq!(done.d,job.d);
        assert!(finish_hunter_tx(&a,&job,0).is_err());
        assert_eq!(a.db.jg(id).unwrap().why,done.why);
    }

    #[tokio::test]
    async fn hunter_phase_requires_durable_authorized_transition_before_external_work() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci,on_,hunt) values('o/r','true',1,1)", pa![]);
        let id = db.jnew("o/r",0,"hunt","fixture","","ready","",json!({}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let mut job = a.db.jg(id).unwrap();
        for trigger in [
            "create trigger corrupt_phase before update of st on jobs when new.st='hunt' begin select raise(ignore); end",
            "create trigger corrupt_phase after update of st on jobs when new.st='hunt' begin update jobs set d='{}' where id=new.id; update jobs set st='drop' where id=new.id; end",
            "create trigger corrupt_phase after update of st on jobs when new.st='hunt' begin update rp set hunt=0 where full=new.repo; end",
            "create trigger corrupt_phase after update of st on jobs when new.st='hunt' begin insert or replace into kv(k,v) values('kill:'||new.id,'true'); end",
        ] {
            a.db.0.lock().unwrap().execute_batch(trigger).unwrap();
            assert!(matches!(hunt(&a,&mut job).await,Err(X::Defer(_))));
            assert_eq!(job.st,"ready");
            assert_eq!(a.db.jg(id).unwrap().st,"ready");
            assert_eq!(a.db.try_n("select hunt from rp where full='o/r'",pa![]).unwrap(),1);
            assert!(!cancellation_requested(&a.db,id).unwrap());
            a.db.0.lock().unwrap().execute_batch("drop trigger corrupt_phase").unwrap();
        }
        a.db.run("update rp set hunt=0 where full='o/r'",pa![]);
        assert!(matches!(hunt(&a,&mut job).await,Err(X::Drop(_))));
        a.db.run("update rp set hunt=1 where full='o/r'",pa![]);
        a.db.jset(id,&[("d",json!({"changed":true}))]);
        assert!(hunter_phase_admit_tx(&a,&mut job).is_err());
        job=a.db.jg(id).unwrap();
        assert!(hunter_phase_admit_tx(&a,&mut job).unwrap());
        assert_eq!(job.st,"hunt");
        assert_eq!(a.db.jg(id).unwrap().st,"hunt");
        assert!(hunter_phase_admit_tx(&a,&mut job).unwrap());
        a.db.jset(id,&[("st",json!("done"))]);
        assert!(hunter_phase_admit_tx(&a,&mut job).is_err());
        assert_eq!(a.db.jg(id).unwrap().st,"done");
    }

    #[test]
    fn hunter_creation_requires_durable_unique_job_and_current_policy() {
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"hunters": 2}));
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        db.run("insert into rp(full,ci,on_,hunt) values('o/r','true',1,1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        for trigger in [
            "create trigger corrupt_hunt before insert on jobs when new.kind='hunt' begin select raise(ignore); end",
            "create trigger corrupt_hunt after insert on jobs when new.kind='hunt' begin update jobs set st='drop' where id=new.id; end",
            "create trigger corrupt_hunt after insert on jobs when new.kind='hunt' begin update rp set hunt=0 where full=new.repo; end",
        ] {
            a.db.0.lock().unwrap().execute_batch(trigger).unwrap();
            assert!(!mk_hunt(&a));
            assert_eq!(a.db.try_n("select count(*) from jobs",pa![]).unwrap(),0);
            assert_eq!(a.db.try_n("select hunt from rp where full='o/r'",pa![]).unwrap(),1);
            assert!(a.act.lock().unwrap().is_empty());
            assert!(a.lk.lock().unwrap().is_empty());
            a.db.0.lock().unwrap().execute_batch("drop trigger corrupt_hunt").unwrap();
        }
        assert!(mk_hunt(&a));
        assert_eq!(a.db.try_n("select count(*) from jobs where kind='hunt' and st='ready'",pa![]).unwrap(),1);
        assert!(a.db.queue_hunter("o/r").unwrap().is_none());
        assert!(!mk_hunt(&a));
        assert_eq!(a.db.try_n("select count(*) from jobs",pa![]).unwrap(),1);
    }

    #[test]
    fn hunter_creation_fails_closed_when_capacity_inventory_errors() {
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"hunters": 2}));
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        db.run(
            "insert into rp(full,ci,on_,hunt) values('o/r','cargo test',1,1)",
            pa![],
        );
        let invalid = db.jnew(
            "o/other",
            0,
            "fix",
            "ready fix",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        db.run("update jobs set d='{' where id=?", pa![invalid]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-hunter-capacity-error-test"),
            1,
            "apollo-office".into(),
        ));

        assert!(hn(&a).is_err());
        assert!(!mk_hunt(&a));
        assert_eq!(a.db.n("select count(*) from jobs where kind='hunt'", pa![]), 0);

        let hunt = a.db.jnew(
            "o/r",
            0,
            "hunt",
            "existing hunt",
            "https://github.com/o/r",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        assert!(!admit(&a, "o/r", "local", hunt));
        assert!(a.act.lock().unwrap().is_empty());
        assert!(a.lk.lock().unwrap().is_empty());
        assert_eq!(a.db.jg(hunt).unwrap().st, "ready");
        assert_eq!(a.db.n("select count(*) from job_schedule", pa![]), 0);
    }

    #[test]
    fn one_lane_can_hunt_only_when_no_fix_needs_it() {
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"hunters": 2}));
        db.run("insert into hs(id,ln,dk,on_) values('local',1,0,1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-single-lane-hunt-test"),
            1,
            "apollo-office".into(),
        ));
        assert_eq!(hn(&a).unwrap(), 1);
        a.db.jnew(
            "o/r",
            0,
            "fix",
            "ready fix",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        assert_eq!(hn(&a).unwrap(), 0);
    }

    #[test]
    fn fixes_are_ranked_ahead_of_hunts() {
        let fix = json!({"st":"ready", "kind":"fix", "prio":0, "id":2});
        let mergecheck = json!({"st":"ready", "kind":"mergecheck", "prio":0, "id":3});
        let hunt = json!({"st":"ready", "kind":"hunt", "prio":0, "id":1});
        assert!(pick_rank(&mergecheck, 0) < pick_rank(&fix, 0));
        assert!(pick_rank(&fix, 0) < pick_rank(&hunt, 0));
        let high_priority_number = json!({"st":"ready", "kind":"fix", "prio":100_000, "id":3});
        assert!(pick_rank(&high_priority_number, 0) < pick_rank(&hunt, 0));
    }

    #[test]
    fn pr_rechecks_reserve_a_worker_lane_from_hunts() {
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"hunters": 2}));
        db.run("insert into hs(id,ln,dk,on_) values('local',2,0,1)", pa![]);
        db.run(
            "insert into rp(full,on_) values('o/enabled',1),('o/disabled',0)",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::path::PathBuf::from("/tmp/apollo-recheck-capacity-test"),
            1,
            "apollo-office".into(),
        ));
        assert_eq!(hn(&a).unwrap(), 2);
        a.db.jnew(
            "o/enabled",
            1,
            "mergecheck",
            "Revalidate PR",
            "",
            "ready",
            "",
            json!({"expected_head":"abc"}),
            Some(42),
            -5.0,
        );
        assert_eq!(hn(&a).unwrap(), 1);
        a.db.jnew(
            "o/disabled",
            1,
            "mergecheck",
            "Revalidate PR",
            "",
            "ready",
            "aguarda worker",
            json!({"expected_head":"def"}),
            Some(43),
            -5.0,
        );
        assert_eq!(
            hn(&a).unwrap(),
            1,
            "a disabled repository must not reserve another lane"
        );
        a.db.run("update jobs set st='review' where kind='mergecheck'", pa![]);
        assert_eq!(
            hn(&a).unwrap(),
            1,
            "an enabled running recheck keeps its lane reservation"
        );
        a.db.run(
            "update jobs set st='done' where repo='o/enabled' and kind='mergecheck'",
            pa![],
        );
        assert_eq!(hn(&a).unwrap(), 2, "a disabled recheck must not suppress hunting");
    }

    #[test]
    fn optimization_verification_requires_every_named_check_before_and_after() {
        let checks = vec![
            "alpha::keeps_order".to_string(),
            "beta::uses_cache".to_string(),
        ];
        let good = "test alpha::keeps_order ... ok\ntest beta::uses_cache ... ok";
        assert!(judgeopt(&checks, 0, good, 0, good).is_empty());

        let before_missing = judgeopt(&checks, 0, "test alpha::keeps_order ... ok", 0, good);
        assert!(before_missing.contains("before the optimization"));
        assert!(before_missing.contains("beta::uses_cache"));

        let after_missing = judgeopt(&checks, 0, good, 0, "test beta::uses_cache ... ok");
        assert!(after_missing.contains("after the optimization"));
        assert!(after_missing.contains("alpha::keeps_order"));

        let red_baseline = judgeopt(
            &checks,
            0,
            "test alpha::keeps_order ... ok\ntest beta::uses_cache ... FAILED",
            0,
            good,
        );
        assert!(red_baseline.contains("before the optimization"));

        assert_eq!(
            missing_named_checks(&["test_foo".to_string()], "test test_foo_extra ... ok"),
            vec!["test_foo"]
        );
        assert_eq!(
            missing_named_checks(&["test_foo".to_string()], "test test_foo ... ignored"),
            vec!["test_foo"]
        );
        assert_eq!(
            missing_named_checks(
                &["beta::keeps_order".to_string()],
                "test alpha::keeps_order ... ok"
            ),
            vec!["beta::keeps_order"]
        );
        assert_eq!(
            missing_named_checks(
                &["alpha::keeps_order".to_string()],
                "test beta::alpha::keeps_order ... ok"
            ),
            vec!["alpha::keeps_order"]
        );
        assert!(missing_named_checks(
            &["alpha::keeps_order".to_string()],
            "test alpha::keeps_order ... ok"
        )
        .is_empty());
        assert!(
            missing_named_checks(&["rejects an error".to_string()], "✓ rejects an error")
                .is_empty()
        );
        assert!(missing_named_checks(
            &["cache_equivalence".to_string()],
            "cache_equivalence: PASS"
        )
        .is_empty());
        assert_eq!(
            missing_named_checks(
                &["rejects an error".to_string()],
                "test rejects an error ... FAILED"
            ),
            vec!["rejects an error"]
        );
        let long_log = format!(
            "test alpha::keeps_order ... ok\n{}",
            "diagnostic output ".repeat(4_000)
        );
        let tail = crate::sh::last(&long_log, 30_000);
        assert!(!missing_named_checks(&checks[..1], &tail).is_empty());
        let retained = format!("test alpha::keeps_order ... ok\n{tail}");
        assert!(missing_named_checks(&checks[..1], &retained).is_empty());
    }

    #[test]
    fn names() {
        let o = "test a::b::c ... FAILED\ntest x ... ok\nFAILED tests/t.py::test_x - assert 1 == 2\n--- FAIL: TestFoo (0.00s)\n  ✕ adds numbers (3 ms)\nnot ok 2 - parses empty\n";
        assert_eq!(
            fails(o),
            vec![
                "TestFoo",
                "a::b::c",
                "adds numbers",
                "parses empty",
                "tests/t.py::test_x"
            ]
        );
    }

    #[test]
    fn auto_merge_only_applies_to_new_bug_fix_prs() {
        let bug = Job::of(json!({"kind":"fix","d":{"feat":false}}));
        assert!(auto_merge_requested(None, true, &bug, true));
        assert!(!auto_merge_requested(None, true, &bug, false));
        assert!(!auto_merge_requested(None, false, &bug, true));
        assert!(!auto_merge_requested(Some(&json!({})), false, &bug, true));
        assert!(auto_merge_requested(Some(&json!({"auto_merge":true})), false, &bug, false));

        let feature = Job::of(json!({"kind":"fix","d":{"feat":true}}));
        assert!(!auto_merge_requested(None, true, &feature, true));
    }

    #[test]
    fn submitted_pr_preserves_latest_watcher_observation_and_pending_reply() {
        let db = crate::db::Db::mem();
        let head = "a".repeat(40);
        let published = "b".repeat(40);
        let j = Job::of(json!({"id":7,"repo":"o/r","kind":"fix","d":{}}));
        db.run("insert into rp(full) values('o/r')", pa![]);
        db.run("insert into jobs(id,repo,num,kind,st,t0) values(7,'o/r',0,'fix','submit',0)",pa![]);
        db.run("insert into prs(repo,num,st,upd,d) values('o/r',1,'open','fresh',?)",pa![json!({"watcher_head":head,"comment_seen_at":"fresh","seen":true,"auto_merge":false,"head_sha":head}).to_string()]);
        db.ack_pr_comments_with_reply("o/r",1,"fresh",&head,&["r1".into()],&json!({"author":"owner","body":"Thanks"})).unwrap();
        let publication = json!({"job":7,"test_cmd":"cargo test","tests":["regression"],"branch":"fix","head":"o/r","head_sha":published,"base_branch":"main","watcher_head":"stale","comment_seen_at":"old","auto_merge":true});
        record_submitted_pr(&db,&j,1,"Title","https://example.test",false,publication.clone()).unwrap();
        let row = db.one("select * from prs where repo='o/r' and num=1",pa![]).unwrap();
        assert_eq!(row["upd"],"fresh");
        assert_eq!(row["d"]["watcher_head"],head);
        assert_eq!(row["d"]["comment_seen_at"],"fresh");
        assert_eq!(row["d"]["head_sha"],published);
        assert_eq!(row["d"]["auto_merge"],false);
        assert_eq!(db.watcher_outbox_counts().unwrap()["pending"],1);
        db.run("update prs set st='merged' where repo='o/r' and num=1",pa![]);
        assert!(record_submitted_pr(&db,&j,1,"Title","https://example.test",false,publication).is_err());
        assert_eq!(db.one("select st from prs where num=1",pa![]).unwrap()["st"],"merged");
    }

    #[test]
    fn submitted_pr_rejects_corrupt_metadata_or_revoked_repository() {
        let db = crate::db::Db::mem();
        let j = Job::of(json!({"id":7,"repo":"o/r","kind":"fix","d":{}}));
        let publication = json!({"job":7,"test_cmd":"cargo test","tests":["regression"],"branch":"fix","head":"o/r","head_sha":"a".repeat(40),"base_branch":"main"});
        db.run("insert into rp(full) values('o/r')",pa![]);
        db.run("insert into jobs(id,repo,num,kind,st,t0) values(7,'o/r',0,'fix','submit',0)",pa![]);
        record_submitted_pr(&db,&j,1,"Title","https://example.test",true,publication.clone()).unwrap();
        assert_eq!(db.one("select d from prs where num=1",pa![]).unwrap()["d"]["auto_merge"],true);
        db.run("update prs set d='invalid' where num=1",pa![]);
        assert!(record_submitted_pr(&db,&j,1,"Title","https://example.test",false,publication.clone()).is_err());
        db.run("update rp set on_=0 where full='o/r'",pa![]);
        assert!(record_submitted_pr(&db,&j,2,"Title","https://example.test",true,publication).is_err());
        assert_eq!(db.n("select count(*) from prs",pa![]),1);
    }

    fn submission_fixture() -> (crate::db::Db, Job, Value, Value) {
        let db = crate::db::Db::mem();
        let j = Job::of(json!({"id":7,"repo":"o/r","kind":"fix","d":{}}));
        db.run("insert into rp(full) values('o/r')",pa![]);
        db.run("insert into jobs(id,repo,num,kind,st,t0) values(7,'o/r',0,'fix','submit',0)",pa![]);
        let sha = "a".repeat(40);
        let publication = json!({"job":7,"test_cmd":"cargo test","tests":["regression"],"branch":"fix","head":"o/r","head_sha":sha,"base_branch":"main"});
        let remote = json!({"id":123,"number":12,"state":"open","html_url":"https://github.com/o/r/pull/12","base":{"repo":{"full_name":"o/r"},"ref":"main"},"head":{"repo":{"full_name":"o/r"},"ref":"fix","sha":sha}});
        (db,j,publication,remote)
    }

    #[test]
    fn submitted_pr_rejects_replaced_job_before_and_during_receipt_registration() {
        let (db, j, publication, remote) = submission_fixture();
        let checkpoint = begin_submit_publication(&db, &j, "Title", &publication, Some(12)).unwrap();
        for field in ["num", "t0"] {
            db.run(&format!("update jobs set {field}=1 where id=7"), pa![]);
            assert!(persist_submit_receipt(&db, &j, &checkpoint, &remote).is_err());
            assert_eq!(db.n("select count(*) from prs", pa![]), 0);
            assert_eq!(db.n("select count(*) from ci_pr_budget", pa![]), 0);
            db.run(&format!("update jobs set {field}=0 where id=7"), pa![]);

            db.0.lock().unwrap().execute_batch(&format!(
                "create trigger fault after insert on prs begin update jobs set {field}=1 where id=7; end"
            )).unwrap();
            assert!(persist_submit_receipt(&db, &j, &checkpoint, &remote).is_err());
            assert_eq!(db.n("select count(*) from prs", pa![]), 0);
            assert_eq!(db.n("select count(*) from ci_pr_budget", pa![]), 0);
            let restored = db.jg(j.id).unwrap();
            assert_eq!(restored.num, j.num);
            assert_eq!(restored.t0, j.t0);
            assert_eq!(load_submit_publication(&db, &j).unwrap(), Some(checkpoint.clone()));
            db.run("drop trigger fault", pa![]);
        }
        assert_eq!(persist_submit_receipt(&db, &j, &checkpoint, &remote).unwrap().1, 12);
        assert_eq!(db.n("select count(*) from prs", pa![]), 1);
        assert_eq!(db.n("select count(*) from ci_pr_budget", pa![]), 1);
    }

    #[test]
    fn publication_binds_pre_pr_ci_debt_atomically_and_idempotently() {
        let (db,mut j,publication,_) = submission_fixture();
        j.d["ci_infra_attempts"] = json!(2);
        db.jd(&j);
        let record = || record_submitted_pr(&db,&j,12,"Title","https://example.test",true,publication.clone());
        db.0.lock().unwrap().execute_batch(
            "create trigger lost_debt after insert on prs begin delete from ci_pr_budget; end;",
        ).unwrap();
        assert!(record().is_err());
        assert_eq!(db.n("select count(*) from prs",pa![]),0);
        assert_eq!(db.n("select count(*) from ci_pr_budget",pa![]),0);
        db.run("drop trigger lost_debt",pa![]);
        record().unwrap();
        record().unwrap();
        let other = db.jnew("o/r",12,"review","PR","","ci","",json!({}),Some(12),0.0);
        let mut next = db.jg(other).unwrap();
        let raw = ci_job_data_raw(&db,&next).unwrap();
        assert_eq!(pr_ci_debt(&db.0.lock().unwrap(),&next).unwrap(),(2,0));
        reserve_ci_budget(&mut next.d).unwrap();
        assert!(persist_ci_job_data(&db,&next,&raw).unwrap());
        let raw = ci_job_data_raw(&db,&next).unwrap();
        reserve_ci_budget(&mut next.d).unwrap();
        assert!(!persist_ci_job_data(&db,&next,&raw).unwrap());
        assert!(record_submitted_pr(&db,&j,13,"Title","https://example.test",true,publication).is_err());
    }

    #[test]
    fn publication_checkpoint_writes_require_exact_readback_and_rollback() {
        let (db,j,publication,remote) = submission_fixture();
        let key = submit_publication_key(&j);
        for fault in [
            "create trigger fault before insert on kv when new.k='submit_publication:7' begin select raise(ignore); end",
            "create trigger fault after insert on kv when new.k='submit_publication:7' begin update kv set v='{}' where k=new.k; end",
            "create trigger fault after insert on kv when new.k='submit_publication:7' begin insert into kv(k,v) values('kill:7','true'); end",
            "create trigger fault after insert on kv when new.k='submit_publication:7' begin update jobs set st='drop' where id=7; end",
            "create trigger fault after insert on kv when new.k='submit_publication:7' begin update rp set on_=0 where full='o/r'; end",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err(),"{fault}");
            assert!(load_submit_publication(&db,&j).unwrap().is_none());
            assert!(db.kg("kill:7").is_null());
            assert_eq!(db.jg(j.id).unwrap().st,"submit");
            assert_eq!(db.n("select on_ from rp where full='o/r'",pa![]),1);
            db.run("drop trigger fault",pa![]);
        }
        let mut checkpoint = begin_submit_publication(&db,&j,"Title",&publication,None).unwrap();
        let original = checkpoint.clone();
        for fault in [
            "create trigger fault before update on kv when new.k='submit_publication:7' begin select raise(ignore); end",
            "create trigger fault after update on kv when new.k='submit_publication:7' begin update kv set v=old.v where k=new.k; end",
            "create trigger fault after update on kv when new.k='submit_publication:7' begin delete from kv where k=new.k; end",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(save_submit_number(&db,&j,&mut checkpoint,12).is_err(),"{fault}");
            assert_eq!(checkpoint,original);
            assert_eq!(load_submit_publication(&db,&j).unwrap(),Some(original.clone()));
            db.run("drop trigger fault",pa![]);
        }
        for fault in [
            "create trigger fault before delete on kv when old.k='submit_publication:7' begin select raise(ignore); end",
            "create trigger fault after delete on kv when old.k='submit_publication:7' begin insert into kv(k,v) values(old.k,old.v); end",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(release_unstarted_publication(&db,&j,&checkpoint).is_err(),"{fault}");
            assert_eq!(load_submit_publication(&db,&j).unwrap(),Some(original.clone()));
            db.run("drop trigger fault",pa![]);
        }
        release_unstarted_publication(&db,&j,&checkpoint).unwrap();
        assert!(db.kg(&key).is_null());
        checkpoint = begin_submit_publication(&db,&j,"Title",&publication,None).unwrap();
        save_submit_number(&db,&j,&mut checkpoint,12).unwrap();
        assert_eq!(load_submit_publication(&db,&j).unwrap(),Some(checkpoint.clone()));
        assert!(release_unstarted_publication(&db,&j,&checkpoint).is_err());
        assert_eq!(persist_submit_receipt(&db,&j,&checkpoint,&remote).unwrap().1,12);
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err());
    }

    #[test]
    fn submission_completion_preserves_receipt_and_rolls_back_silent_writes() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r')",pa![]);
        let sha = "a".repeat(40);
        let id = db.jnew("o/r",12,"fix","Fixture","","submit","",json!({"published_sha":sha}),None,0.0);
        let j = db.jg(id).unwrap();
        let publication = json!({"job":id,"test_cmd":"cargo test","tests":["regression"],"branch":"fix","head":"o/r","head_sha":sha,"base_branch":"main"});
        let remote = json!({"number":12,"state":"open","html_url":"https://github.com/o/r/pull/12","base":{"repo":{"full_name":"o/r"},"ref":"main"},"head":{"repo":{"full_name":"o/r"},"ref":"fix","sha":sha}});
        let url = "https://github.com/o/r/pull/12";
        let mut checkpoint = begin_submit_publication(&db,&j,"Fixture",&publication,None).unwrap();
        save_submit_number(&db,&j,&mut checkpoint,12).unwrap();
        assert!(finish_submit_job(&db,&j,url,12).is_err(),"receipt not registered");
        persist_submit_receipt(&db,&j,&checkpoint,&remote).unwrap();
        let before = db.try_all("select * from jobs where id=?",pa![id]).unwrap();
        let prs = db.try_all("select * from prs",pa![]).unwrap();
        for fault in [
            "create trigger fault before update on jobs when new.st='done' begin select raise(ignore); end",
            "create trigger fault after update on jobs when new.st='done' begin update jobs set st='submit' where id=new.id; end",
            "create trigger fault after update on jobs when new.st='done' begin update jobs set d='{}' where id=new.id; end",
            "create trigger fault after update on jobs when new.st='done' begin delete from kv where k='submit_publication:'||new.id; end",
            "create trigger fault after update on jobs when new.st='done' begin delete from ci_pr_budget where job=new.id; end",
            "create trigger fault after update on jobs when new.st='done' begin delete from prs where repo=new.repo and num=new.pr; end",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(finish_submit_job(&db,&j,url,12).is_err(),"{fault}");
            assert_eq!(db.try_all("select * from jobs where id=?",pa![id]).unwrap(),before);
            assert_eq!(db.try_all("select * from prs",pa![]).unwrap(),prs);
            assert_eq!(load_submit_publication(&db,&j).unwrap(),Some(checkpoint.clone()));
            assert_eq!(db.n("select count(*) from ci_pr_budget",pa![]),1);
            db.run("drop trigger fault",pa![]);
        }
        assert!(finish_submit_job(&db,&j,url,13).is_err());
        assert!(finish_submit_job(&db,&j,"",0).is_err());
        finish_submit_job(&db,&j,url,12).unwrap();
        assert_eq!(db.jg(id).unwrap().st,"done");
        assert_eq!(db.jg(id).unwrap().pr,Some(12));
        assert_eq!(load_submit_publication(&db,&j).unwrap(),Some(checkpoint));
        assert!(finish_submit_job(&db,&j,url,12).is_err());
    }

    #[test]
    fn confirmed_fix_receipt_restores_missing_sha_without_republication() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r')",pa![]);
        let id = db.jnew("o/r",12,"fix","Fixture","","submit","",json!({}),None,0.0);
        let mut j = db.jg(id).unwrap();
        let sha = "a".repeat(40);
        let p = json!({"job":id,"test_cmd":"cargo test","tests":["regression"],"branch":"fix","head":"o/r","head_sha":sha,"base_branch":"main"});
        let remote = json!({"number":12,"state":"open","html_url":"https://github.com/o/r/pull/12","base":{"repo":{"full_name":"o/r"},"ref":"main"},"head":{"repo":{"full_name":"o/r"},"ref":"fix","sha":sha}});
        let checkpoint = begin_submit_publication(&db,&j,"Fixture",&p,Some(12)).unwrap();
        persist_submit_receipt(&db,&j,&checkpoint,&remote).unwrap();
        assert!(finish_submit_job(&db,&j,"https://github.com/o/r/pull/12",12).is_err());
        persist_confirmed_publication_sha(&db,&mut j,&checkpoint).unwrap();
        finish_submit_job(&db,&j,"https://github.com/o/r/pull/12",12).unwrap();
        assert_eq!(db.jg(id).unwrap().d["published_sha"],sha);
        assert_eq!(load_submit_publication(&db,&j).unwrap(),Some(checkpoint));
    }

    #[test]
    fn submission_completion_distinguishes_existing_pr_and_dry_run() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r')",pa![]);
        let sha = "a".repeat(40);
        for kind in ["review","rebase"] {
            let old = "b".repeat(40);
            let tree = "c".repeat(40);
            let base = "d".repeat(40);
            let id = db.jnew("o/r",12,kind,"Fixture","","submit","",json!({"head":"o/r","br":"fix","old":old,"mn":"main","ci_tree":tree,"ci_verified_at":1,"publish_tree":tree}),Some(12),0.0);
            let mut j = db.jg(id).unwrap();
            let p = json!({"operation":"update","job":id,"kind":kind,"head":"o/r","branch":"fix","source":old,"base_branch":"main","base_sha":base,"head_sha":sha,"tree":tree});
            let checkpoint = begin_submit_publication(&db,&j,"Fixture",&p,Some(12)).unwrap();
            assert!(update_dispatch_current(&db,&j,&checkpoint).unwrap());
            let key = submit_publication_key(&j);
            db.ks(&key,&json!({}));
            assert!(!update_dispatch_current(&db,&j,&checkpoint).unwrap());
            db.kd(&key);
            assert!(!update_dispatch_current(&db,&j,&checkpoint).unwrap());
            db.ks(&key,&checkpoint);
            db.ks(&format!("kill:{id}"),&json!(true));
            assert!(!update_dispatch_current(&db,&j,&checkpoint).unwrap());
            db.kd(&format!("kill:{id}"));
            db.run("update rp set on_=0 where full='o/r'",pa![]);
            assert!(!update_dispatch_current(&db,&j,&checkpoint).unwrap());
            db.run("update rp set on_=1 where full='o/r'",pa![]);
            let mut altered = j.clone();
            altered.d["ap"] = json!(true);
            db.jd(&altered);
            assert!(!update_dispatch_current(&db,&j,&checkpoint).unwrap());
            db.jd(&j);
            assert!(update_dispatch_current(&db,&j,&checkpoint).unwrap());
            let mut remote = json!({"number":12,"state":"open","html_url":"https://github.com/o/r/pull/12","base":{"repo":{"full_name":"o/r"},"ref":"main","sha":base},"head":{"repo":{"full_name":"o/r"},"ref":"fix","sha":old}});
            let commit = json!({"sha":sha,"tree":{"sha":tree}});
            assert!(!confirmed_update_target(&j,&checkpoint,&remote,&commit));
            remote["head"]["sha"] = json!(sha);
            assert!(confirmed_update_target(&j,&checkpoint,&remote,&commit));
            let mut wrong = commit.clone();
            wrong["tree"]["sha"] = json!("e".repeat(40));
            assert!(!confirmed_update_target(&j,&checkpoint,&remote,&wrong));
            let mut wrong = remote.clone();
            wrong["base"]["sha"] = json!("e".repeat(40));
            assert!(!confirmed_update_target(&j,&checkpoint,&wrong,&commit));
            assert!(begin_submit_publication(&db,&j,"Fixture",&p,Some(12)).is_err());
            assert!(finish_submit_job(&db,&j,"https://github.com/o/r/pull/12",12).is_err());
            db.run("create trigger fault after update on jobs begin update jobs set d=old.d where id=new.id; end",pa![]);
            assert!(persist_confirmed_publication_sha(&db,&mut j,&checkpoint).is_err());
            assert!(j.d["published_sha"].is_null());
            assert_eq!(load_submit_publication(&db,&j).unwrap(),Some(checkpoint.clone()));
            db.run("drop trigger fault",pa![]);
            persist_confirmed_publication_sha(&db,&mut j,&checkpoint).unwrap();
            let mut drifted = j.clone();
            drifted.d["publish_tree"] = json!("e".repeat(40));
            db.jd(&drifted);
            assert!(finish_submit_job(&db,&j,"https://github.com/o/r/pull/12",12).is_err());
            assert_eq!(db.jg(id).unwrap().st,"submit");
            assert_eq!(load_submit_publication(&db,&j).unwrap(),Some(checkpoint.clone()));
            db.jd(&j);
            finish_submit_job(&db,&j,"https://github.com/o/r/pull/12",12).unwrap();
            assert_eq!(db.jg(id).unwrap().pr,Some(12));
        }
        let id = db.jnew("o/r",13,"fix","Fixture","","submit","",json!({"dry":true}),None,0.0);
        let j = db.jg(id).unwrap();
        assert!(finish_submit_job(&db,&j,"https://github.com/o/r/pull/13",13).is_err());
        finish_submit_job(&db,&j,"",0).unwrap();
        assert_eq!(db.jg(id).unwrap().why,"DRY");
        assert_eq!(db.jg(id).unwrap().pr,None);
    }

    #[test]
    fn publication_receipt_survives_failed_registration_without_second_creation() {
        let (db,j,publication,remote) = submission_fixture();
        let mut checkpoint = begin_submit_publication(&db,&j,"Title",&publication,None).unwrap();
        assert!(checkpoint["number"].is_null());
        assert_eq!(checkpoint["auto_merge"],true);
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err());
        // Simulate successful creation once, followed by failure of local registration.
        save_submit_number(&db,&j,&mut checkpoint,12).unwrap();
        db.run("create trigger fail_registration before insert on prs begin select raise(abort,'injected failure'); end",pa![]);
        assert!(persist_submit_receipt(&db,&j,&checkpoint,&remote).is_err());
        let recovered = load_submit_publication(&db,&j).unwrap().unwrap();
        assert_eq!(recovered["number"],12);
        assert_eq!(recovered["auto_merge"],true);
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err());
        db.run("drop trigger fail_registration",pa![]);
        assert_eq!(persist_submit_receipt(&db,&j,&recovered,&remote).unwrap(),("https://github.com/o/r/pull/12".into(),12));
        assert_eq!(db.one("select d from prs where num=12",pa![]).unwrap()["d"]["auto_merge"],true);
        let mut closed = remote.clone();
        closed["state"] = json!("closed");
        assert!(persist_submit_receipt(&db,&j,&recovered,&closed).is_err());
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err());
    }

    #[test]
    fn startup_preserves_auto_publication_receipt_without_granting_approval() {
        let (db,j,publication,remote) = submission_fixture();
        db.run("update rp set mode='auto' where full='o/r'",pa![]);
        let mut checkpoint = begin_submit_publication(&db,&j,"Title",&publication,None).unwrap();
        save_submit_number(&db,&j,&mut checkpoint,12).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        recover(&a).unwrap();
        let resumed = a.db.jg(j.id).unwrap();
        assert_eq!(resumed.st,"submit");
        assert_ne!(resumed.d["ap"],true);
        assert!(!needs_owner_approval(&a,&resumed));
        let saved = load_submit_publication(&a.db,&resumed).unwrap().unwrap();
        assert_eq!(saved,checkpoint);
        assert!(begin_submit_publication(&a.db,&resumed,"Title",&publication,None).is_err());
        assert_eq!(persist_submit_receipt(&a.db,&resumed,&saved,&remote).unwrap().1,12);
        assert_eq!(a.db.n("select count(*) from prs",pa![]),1);
        a.db.run("update rp set mode='manual' where full='o/r'",pa![]);
        recover(&a).unwrap();
        let resumed = a.db.jg(j.id).unwrap();
        assert_eq!(resumed.st,"submit");
        assert!(needs_owner_approval(&a,&resumed));
        assert_ne!(resumed.d["ap"],true);
        assert_eq!(load_submit_publication(&a.db,&resumed).unwrap().unwrap(),checkpoint);
    }

    #[test]
    fn publication_intent_rechecks_cancellation_inside_transaction() {
        let (db,j,publication,_) = submission_fixture();
        assert!(!cancellation_requested(&db,j.id).unwrap());
        db.ks(&format!("kill:{}",j.id),&json!(true));
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err());
        assert!(load_submit_publication(&db,&j).unwrap().is_none());
        db.ks(&format!("kill:{}",j.id),&json!("invalid"));
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err());
        db.ks(&format!("kill:{}",j.id),&json!(false));
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_ok());
    }

    #[test]
    fn proven_unstarted_intent_can_retry_but_confirmed_receipt_cannot_be_cleared() {
        let (db,j,publication,remote) = submission_fixture();
        let first = begin_submit_publication(&db,&j,"Title",&publication,None).unwrap();
        release_unstarted_publication(&db,&j,&first).unwrap();
        assert!(load_submit_publication(&db,&j).unwrap().is_none());
        let mut second = begin_submit_publication(&db,&j,"Title",&publication,None).unwrap();
        save_submit_number(&db,&j,&mut second,12).unwrap();
        assert!(release_unstarted_publication(&db,&j,&first).is_err());
        assert!(release_unstarted_publication(&db,&j,&second).is_err());
        assert_eq!(persist_submit_receipt(&db,&j,&second,&remote).unwrap().1,12);
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err());
    }

    #[test]
    fn ambiguous_publication_intent_never_allows_another_creation() {
        let (db,j,publication,remote) = submission_fixture();
        begin_submit_publication(&db,&j,"Title",&publication,None).unwrap();
        let recovered = load_submit_publication(&db,&j).unwrap().unwrap();
        assert!(persist_submit_receipt(&db,&j,&recovered,&remote).is_err());
        assert!(begin_submit_publication(&db,&j,"Title",&publication,None).is_err());
        assert_eq!(db.n("select count(*) from prs",pa![]),0);
    }

    #[tokio::test]
    async fn fix_push_intent_preserves_exact_candidate_and_rejects_replacement() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)",pa![]);
        let sha = "a".repeat(40);
        let tree = "b".repeat(40);
        let base = "c".repeat(40);
        let id = db.jnew("o/r",1,"fix","fixture","","submit","",json!({
            "h":"local","br":"fix/1","mn":"main","base":base,"ap":true,
            "ci_tree":tree,"ci_verified_at":1,"publish_tree":tree,"ci_infra_attempts":2
        }),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,std::env::temp_dir(),1,"x".into()));
        let mut job = a.db.jg(id).unwrap();
        let mut data = job.d.clone();
        data["publication_actor"] = json!({"identity":publication_job_identity(&job),"account_id":9,"source_id":12});
        persist_recovery_metadata(&a,&mut job,data,None).unwrap();
        let publication = json!({"job":id,"head":"o/r","branch":"fix/1","base_branch":"main",
                                 "head_sha":sha,"test_cmd":"true","tests":["regression"]});
        persist_fix_push_intent(&a,&mut job,"Title","Body",&publication).unwrap();
        let intent = job.d["fix_push_intent"].clone();
        assert_eq!(fix_push_publication(&job,&intent).unwrap(),publication);
        assert!(persist_fix_push_intent(&a,&mut job,"Title","Body",&publication).is_err());
        let observed = a.db.observe_retry(id).unwrap();
        let mut retry = observed.job.clone();
        let delay = deferred_delay(&mut retry,true,false,false);
        a.db.defer_host_retry(&observed,&retry,now()+delay,"push unconfirmed").unwrap();
        recover(&a).unwrap();
        let waiting = a.db.jg(id).unwrap();
        assert_eq!(waiting.st,"submit");
        assert_eq!(waiting.d["fix_push_intent"],intent);
        assert_eq!(waiting.d["ap"],true);
        assert_eq!(waiting.d["ci_infra_attempts"],2);
        let mut replacement = waiting.clone();
        replacement.t0 += 1;
        assert!(fix_push_publication(&replacement,&intent).is_err());
        let mut changed = waiting.clone();
        changed.d["publish_tree"] = json!("d".repeat(40));
        assert!(fix_push_publication(&changed,&intent).is_err());
        let mut other = intent.clone();
        other["publication"]["head"] = json!("other/r");
        assert!(fix_push_publication(&waiting,&other).is_err());
        // A policy change during resume must not turn a recorded push into
        // a fresh approval preview or clean its reserved checkout.
        a.db.run("update rp set mode='ask' where full='o/r'",pa![]);
        let mut revoked = waiting.d.clone();
        revoked["ap"] = json!(false);
        a.db.jset(id,&[("d",revoked)]);
        let mut job = a.db.jg(id).unwrap();
        assert!(matches!(submit(&a,&mut job).await,Err(X::Defer(reason)) if reason.contains("authorization changed")));
        assert_eq!(a.db.jg(id).unwrap().st,"submit");
        assert_eq!(a.db.jg(id).unwrap().d["fix_push_intent"],intent);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fork_dispatch_is_once_and_reconciles_exact_parent_and_account() {
        let _lock = lock_provider_command_env().await;
        let directory = std::env::temp_dir().join(format!("apollo-fork-{}",hex::encode(rand::random::<[u8;8]>())));
        std::fs::create_dir_all(&directory).unwrap();
        let github = directory.join("gh");
        let marker = directory.join("calls");
        let stage_file = directory.join("stage");
        std::fs::write(&stage_file,"absent").unwrap();
        std::fs::write(&github,r##"#!/usr/bin/python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
with open(os.environ["APOLLO_FORK_CALLS"],"a") as f:
    f.write(" ".join(args)+"\n")
stage = Path(os.environ["APOLLO_FORK_STAGE"]).read_text()
if args == ["api","user"]:
    print(json.dumps({"login":"worker","id":9}))
elif args == ["api","repos/o/r"]:
    print(json.dumps({"full_name":"o/r","id":12,"permissions":{"push":False}}))
elif args == ["api","repos/worker/r"]:
    if stage == "absent":
        print("gh: Not Found (HTTP 404)",file=sys.stderr)
        sys.exit(1)
    print(json.dumps({"full_name":"worker/r","fork":True,"owner":{"id":9},
          "parent":{"id":12 if stage=="healthy" else 99,"full_name":"o/r"},
          "permissions":{"push":True},"archived":False,"disabled":False}))
elif args[:4] == ["api","-X","POST","repos/o/r/forks"]:
    print("connection lost",file=sys.stderr)
    sys.exit(1)
else:
    sys.exit(99)
"##).unwrap();
        std::fs::set_permissions(&github,std::fs::Permissions::from_mode(0o700)).unwrap();
        let _gh = EnvVarGuard::set("APOLLO_OFFICE_GH",github.as_os_str());
        let _calls = EnvVarGuard::set("APOLLO_FORK_CALLS",marker.as_os_str());
        let _stage = EnvVarGuard::set("APOLLO_FORK_STAGE",stage_file.as_os_str());
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)",pa![]);
        let id = db.jnew("o/r",1,"fix","fixture","","submit","",json!({"ap":true}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db,directory.clone(),1,"x".into()));
        let mut job = a.db.jg(id).unwrap();
        assert!(matches!(fix_publication_destination(&a,&mut job,true).await,Err(X::Defer(_))));
        assert_eq!(job.d["fork_intent"]["target"],"worker/r");
        recover(&a).unwrap();
        let mut job = a.db.jg(id).unwrap();
        assert!(matches!(fix_publication_destination(&a,&mut job,true).await,Err(X::Defer(_))));
        std::fs::write(&stage_file,"wrong").unwrap();
        assert!(matches!(fix_publication_destination(&a,&mut job,true).await,Err(X::Defer(_))));
        std::fs::write(&stage_file,"healthy").unwrap();
        assert_eq!(fix_publication_destination(&a,&mut job,true).await.unwrap(),"worker/r");
        assert_eq!(fix_publication_destination(&a,&mut job,false).await.unwrap(),"worker/r");
        std::fs::write(&stage_file,"absent").unwrap();
        assert!(matches!(fix_publication_destination(&a,&mut job,false).await,Err(X::Defer(_))));
        let calls = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(calls.lines().filter(|line| line.starts_with("api -X POST")).count(),1);
        assert_eq!(job.d["ap"],true);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn submitted_pr_inventory_rejects_ambiguous_and_incomplete_targets() {
        let (_,_,publication,remote) = submission_fixture();
        assert_eq!(select_submit_pr(&[],"o/r",&publication).unwrap(),None);
        assert_eq!(select_submit_pr(std::slice::from_ref(&remote),"o/r",&publication).unwrap(),Some(12));
        assert!(select_submit_pr(&[json!({})],"o/r",&publication).is_err());
        assert!(select_submit_pr(&[remote.clone(),remote.clone()],"o/r",&publication).is_err());
        for (field,value) in [("sha",json!("b".repeat(40))),("repo",Value::Null),("repo",json!({"full_name":""}))] {
            let mut changed=remote.clone();
            changed["head"][field]=value;
            assert!(select_submit_pr(&[changed],"o/r",&publication).is_err());
        }
        let mut another=remote.clone();
        another["number"]=json!(13);
        another["html_url"]=json!("https://github.com/o/r/pull/13");
        assert!(select_submit_pr(&[remote,another],"o/r",&publication).is_err());
    }

    #[test]
    fn ci_result_requires_successful_transport_and_matching_attempt_trailer() {
        let nonce = "attempt";
        let (exit, output) = ci_run_result(0, "test ok\n[ci-exit:attempt:0]\n".into(), nonce);
        assert_eq!(exit, 0);
        assert!(!lost(&output));
        let (exit, output) = ci_run_result(0, "test failed\n[ci-exit:attempt:101]\n".into(), nonce);
        assert_eq!(exit, 101);
        assert!(!lost(&output));
        for (status, text) in [
            (255, "[ci-exit:attempt:0]"),
            (1, "[ci-exit:attempt:0]"),
            (0, "[exit 0]"),
            (0, "[ci-exit:old:0]"),
            (0, "[ci-exit:attempt:-1]"),
            (0, "[ci-exit:attempt:256]"),
            (0, "test [ci-exit:attempt:0]"),
            (0, "[ci-exit:attempt:0]\ncleanup failed"),
            (0, ""),
        ] {
            let (exit, output) = ci_run_result(status, text.into(), nonce);
            assert_eq!(exit, -1, "{status}: {text}");
            assert!(lost(&output));
        }
    }

    #[test]
    fn infra() {
        let o = "CI: 6 passed, FAILED at `deny`: cargo-deny is required in CI: cargo install cargo-deny --locked\nxtask ci: error: ci failed at `deny`\n[exit 1]";
        assert!(!lost(o));
        assert!(lost("Compiling foo\n"));
        assert_eq!(tool(o).unwrap().1.as_deref(), Some("cargo-deny"));
        assert_eq!(
            tool("error: no such command: `nextest`\n[exit 101]")
                .unwrap()
                .1
                .as_deref(),
            Some("cargo-nextest")
        );
        assert_eq!(
            tool("sh: 1: pnpm: command not found\n[exit 127]")
                .unwrap()
                .1,
            None
        );
        assert!(tool("test a ... FAILED\n[exit 101]").is_none());
    }

    #[test]
    fn judging() {
        let ts = vec!["m::t_empty".to_string()];
        assert!(judge(
            &ts,
            101,
            "test m::t_empty ... FAILED\npanicked at x",
            0,
            "test m::t_empty ... ok"
        )
        .is_empty());
        assert!(judge(&ts, 0, "", 0, "").contains("already passes"));
        assert!(judge(&ts, 101, "error[E0425]: cannot find", 0, "").contains("does not compile"));
        assert!(judge(&ts, 1, "something else failed", 0, "").contains("No failure"));
        assert!(
            judge(&ts, 101, "test m::t_empty ... FAILED", 1, "boom").contains("fails with the fix")
        );
        assert!(judge(&ts, 101, "t_empty FAILED", 1, "boom").contains("No failure"));
        assert!(judge(&ts, 1, "t_empty", 0, "[checkout failed]").contains("checkout"));
        assert!(judgef(
            &ts,
            101,
            "error[E0425]: cannot find function",
            0,
            "test m::t_empty ... ok"
        )
        .is_empty());
        assert!(judgef(
            &ts,
            101,
            "error[E0425]: cannot find function",
            0,
            "test other ... ok"
        )
        .contains("None of the named"));
        assert!(judgef(
            &ts,
            101,
            "error[E0425]: cannot find function",
            1,
            "test m::t_empty ... FAILED"
        )
        .contains("fails with the feature"));
        assert!(judgef(&ts, 0, "", 0, "").contains("already passes"));
        assert!(
            judgef(&ts, 101, "test m::t_empty ... FAILED", 1, "boom").contains("with the feature")
        );
    }

    #[test]
    fn optimization_requires_the_same_named_checks_to_pass_before_and_after() {
        let ts = vec!["suite::case".to_string()];
        let pass = "test suite::case ... ok";
        assert!(judgeopt(&ts, 0, pass, 0, pass).is_empty());
        assert!(judgeopt(&ts, 101, "test suite::case ... FAILED", 0, pass)
            .contains("fail before the optimization"));
        assert!(judgeopt(&ts, 0, pass, 101, "test suite::case ... FAILED")
            .contains("fail after the optimization"));
        assert!(judgeopt(&ts, 0, "running 0 tests", 0, pass)
            .contains("Named checks are missing or did not pass before"));
        assert!(judgeopt(&ts, 0, pass, 0, "running 0 tests")
            .contains("Named checks are missing or did not pass after"));
        assert!(judgeopt(&ts, 0, "[checkout failed]", 0, pass).contains("checkout"));
    }

    #[test]
    fn pr_quota_zero_means_unlimited() {
        // A missing cap does not block either new PRs or work already in flight.
        assert!(!repo_limit_reached(0, 0, 0, 0));
        assert!(!repo_limit_reached(2, 1_000_000, 0, 0));
        // Positive caps retain the existing inclusive boundary.
        assert!(!repo_limit_reached(1, 0, 2, 0));
        assert!(repo_limit_reached(2, 0, 2, 0));
        assert!(repo_limit_reached(3, 0, 2, 0));
        assert!(!repo_limit_reached(0, 4, 0, 5));
        assert!(repo_limit_reached(0, 5, 0, 5));
    }

    #[test]
    fn conventional_commit_subject_is_distinct_from_pull_request_title() {
        let portuguese = "Rejeitar datas civis inválidas nas entregas RMA";
        let title = pr_title(None, &json!({"title": portuguese}), "outra causa").unwrap();
        let subject = commit_subject(&title, false).unwrap();
        assert_eq!(
            subject,
            "fix: Rejeitar datas civis inválidas nas entregas RMA"
        );
        // PR titles remain human-readable and do not acquire a forced prefix.
        assert_eq!(title, portuguese);
        assert_eq!(
            commit_subject("fix(rma): validar datas civis", false).unwrap(),
            "fix(rma): validar datas civis"
        );
        assert_eq!(
            commit_subject("Adicionar avisos de RMA", true).unwrap(),
            "feat: Adicionar avisos de RMA"
        );
        assert_eq!(
            commit_subject("Corrigir falha\nMSG\ncomando inesperado", false).unwrap(),
            "fix: Corrigir falha"
        );
        assert!(commit_subject("   \n ", false).is_err());
        let long = "x".repeat(200);
        assert_eq!(commit_subject(&long, false).unwrap().chars().count(), 120);
    }

    #[test]
    fn optimization_commits_do_not_claim_unmeasured_performance_gains() {
        assert_eq!(
            optimization_commit_subject("perf: Reduce repeated parsing").unwrap(),
            "refactor: Reduce repeated parsing"
        );
        assert_eq!(
            optimization_commit_subject("Simplify internal lookup").unwrap(),
            "refactor: Simplify internal lookup"
        );
        assert!(optimization_commit_subject("perf: ").is_err());
        assert!(optimization_commit_subject("refactor(core):").is_err());
    }

    #[test]
    fn pull_request_title_falls_back_when_generated_title_is_blank() {
        let description = json!({"title": "   "});
        assert_eq!(
            pr_title(None, &description, "Datas de RMA inválidas").unwrap(),
            "Datas de RMA inválidas"
        );
        assert_eq!(
            pr_title(Some("Título aprovado"), &description, "Outro").unwrap(),
            "Título aprovado"
        );
        assert_eq!(
            pr_title(None, &json!({"title": "  Linha útil\nMSG"}), "").unwrap(),
            "Linha útil"
        );
        assert!(pr_title(None, &json!({"title": ""}), "  ").is_err());
    }

    #[test]
    fn bodies() {
        let j = Job::of(
            json!({"id": 5, "repo": "o/r", "num": 12, "kind": "fix", "title": "T", "d": {"mn": "main", "known": []}}),
        );
        let f = json!({"cause": "c", "fix": "f", "tests": ["t1"], "test_cmd": "cargo test t1", "untouched": ""});
        let b = body_lang(&j, &f, "cargo test", FOOT, false);
        assert!(b.starts_with("Fixes #12"));
        assert!(b.contains("`t1`: fails on `main`"));
        assert!(b.ends_with(FOOT));
        assert!(!body_lang(&j, &f, "cargo test", "", false).contains(FOOT));
        assert!(
            body_lang(&j, &f, "cargo test", FOOT0, false).ends_with(FOOT0)
                && !FOOT0.contains("ApolloOffice")
        );
        let h = Job::of(
            json!({"id": 6, "repo": "o/r", "num": 0, "kind": "fix", "title": "T", "d": {"mn": "main", "hunt": {"where": "a.rs:3", "title": "x"}}}),
        );
        let b = body_lang(
            &h,
            &json!({"cause": "Fixes #0. c", "fix": "f", "tests": ["a", "b"], "test_cmd": "t"}),
            "make test",
            FOOT,
            false,
        );
        assert!(b.starts_with("Found while testing `a.rs:3`"));
        assert!(!b.contains("#0"));
        assert!(b.contains("Regression tests `a`, `b`: fail on"));
        let fj = Job::of(
            json!({"id": 7, "repo": "o/r", "num": 9, "kind": "fix", "title": "T", "d": {"mn": "main", "feat": true}}),
        );
        let b = body_lang(&fj, &f, "cargo test", "", false);
        assert!(b.starts_with("Closes #9"));
        assert!(b.contains("## Why") && b.contains("## Change") && !b.contains("## Cause"));
        assert!(b.contains("Test `t1`: fails on `main` without the change"));
    }

    #[test]
    fn issue_closure_survives_pr_templates_without_duplicating_links() {
        let bug = Job::of(json!({"id": 5, "repo": "o/r", "num": 12, "kind": "fix", "d": {}}));
        assert_eq!(ensure_issue_closure(&bug, "Template content".into()), "Template content\n\nFixes #12");
        assert_eq!(ensure_issue_closure(&bug, "Template content\n\ncloses #12".into()), "Template content\n\ncloses #12");
        assert_eq!(ensure_issue_closure(&bug, "`Closes #12`".into()), "`Closes #12`\n\nFixes #12");
        assert_eq!(ensure_issue_closure(&bug, "```text\nCloses #12\n```".into()), "```text\nCloses #12\n```\n\nFixes #12");

        let feature = Job::of(json!({"id": 6, "repo": "o/r", "num": 13, "kind": "fix", "d": {"feat": true}}));
        assert_eq!(ensure_issue_closure(&feature, "Template content".into()), "Template content\n\nCloses #13");

        let found_by_hunter = Job::of(json!({"id": 7, "repo": "o/r", "num": 0, "kind": "fix", "d": {"hunt": {"title": "bug"}}}));
        assert_eq!(ensure_issue_closure(&found_by_hunter, "Template content".into()), "Template content");
    }

    #[test]
    fn junks() {
        assert!(junk("__pycache__/tb.cpython-314.pyc"));
        assert!(junk("tests/__pycache__/x.pyc"));
        assert!(junk("build/a.o"));
        assert!(!junk("tb.py"));
        assert!(!junk("src/main.rs"));
    }

    #[test]
    fn gitcfg() {
        let u = "https://github.com/o/r.git";
        let l = "core.repositoryformatversion=0\ncore.filemode=true\nremote.origin.url=https://github.com/o/r.git\nremote.origin.fetch=+refs/heads/*:refs/remotes/origin/*\nremote.origin.promisor=true\nremote.origin.partialclonefilter=blob:none\nbranch.main.remote=origin\nbranch.main.merge=refs/heads/main\nuser.name=T\nuser.email=t@t\nextensions.partialclone=origin\n";
        assert!(cfg_ok(l, u).is_ok());
        assert!(cfg_ok(&format!("{l}core.fsmonitor=curl x\n"), u).is_err());
        assert!(cfg_ok(&format!("{l}core.hookspath=/tmp/h\n"), u).is_err());
        assert!(cfg_ok(
            &format!("{l}url.https://evil/.insteadof=https://github.com/\n"),
            u
        )
        .is_err());
        assert!(cfg_ok(&format!("{l}include.path=/tmp/x\n"), u).is_err());
        assert!(cfg_ok(&l.replace("github.com/o/r", "evil.com/o/r"), u).is_err());
    }

    #[test]
    fn slugs() {
        let j = Job::of(
            json!({"id": 5, "repo": "o/r", "num": 12, "title": "Crash on empty input!!", "d": {}}),
        );
        assert_eq!(bslug(&j), "fix/12-crash-on-empty-input");
        assert_eq!(slug("a/b"), "a__b");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn subscription_review_returns_free_author_feedback_and_stages_proposal() {
        let _cli_lock = crate::ai::CLI_TEST_LOCK.lock().await;
        use std::os::unix::fs::PermissionsExt;
        let dd = std::env::temp_dir().join(format!(
            "apollo-review-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let repo = dd.join("work/o__r");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("sum.py"), "def add(a,b): return a-b\n").unwrap();
        git(&["add", "sum.py"]);
        git(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@localhost",
            "commit",
            "-qm",
            "base",
        ]);
        let base = git(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("sum.py"), "def add(a,b): return 5\n").unwrap();
        git(&["add", "sum.py"]);
        git(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@localhost",
            "commit",
            "-qm",
            "bad hardcoded fix",
        ]);
        let cli = dd.join("review-cli");
        std::fs::write(&cli,r##"#!/usr/bin/python3
import sys,json,pathlib
args=sys.argv[1:];text=sys.stdin.read()
assert 'read-only' in args and '--ignore-user-config' in args
assert not any('mcp_servers.office' in x for x in args), 'reviewer must have no worker tools'
assert 'def add(a,b): return 5' in text
assert 'real fixture verification: negative addition fails' in text
answer=json.dumps({'ok':False,'issues':['Replace hardcoded 5 with a+b; test negative values too.'],'lesson':{'mistake':'Hardcoded example instead of general arithmetic.','correction':'Implement a+b.','verification':'Exercise positive and negative integers.'}})
pathlib.Path(args[args.index('-o')+1]).write_text(answer)
print(json.dumps({'type':'item.completed','item':{'type':'agent_message','text':answer}}))
print(json.dumps({'type':'turn.completed','usage':{'input_tokens':10,'output_tokens':10}}))
"##).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _provider_env_lock = lock_provider_command_env().await;
        let _codex_env = EnvVarGuard::set("APOLLO_OFFICE_CODEX", cli.as_os_str());
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"free_first":true}));
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)",
            pa![],
        );
        db.run(
            "insert into rp(full,ci) values('o/r','python3 sum.py')",
            pa![],
        );
        let id=db.jnew("o/r",0,"fix","addition bug","", "fix","",json!({"h":"local","base":base,"ext":{"src":"fixture"},"verification_feedback":"real fixture verification: negative addition fails"}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            dd.clone(),
            1,
            "apollo-office".into(),
        ));
        let mut job = a.db.jg(id).unwrap();
        let mut f = json!({"title":"Fix addition","cause":"subtraction","fix":"hardcode five"});
        let feedback = review(&a, &mut job, &mut f).await.unwrap();
        assert!(feedback.contains("Replace hardcoded 5"));
        assert_eq!(a.db.jg(id).unwrap().d["last_review"]["model"], "codex:");
        assert_eq!(
            a.db.n("select count(*) from kv where k like 'lesson:%'", pa![]),
            1
        );
        assert!(
            !a.db.jg(id).unwrap().d["ms"]
                .as_array()
                .map(|v| v.contains(&json!("codex:")))
                .unwrap_or(false),
            "review must not claim code authorship"
        );
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[test]
    fn review_phase_admission_uses_persisted_allowlisted_state() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 7, "mergecheck", "PR review", "", "ready", "", json!({}), Some(7), 0.0);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(review_phase_admit_tx(&app, &mut job).unwrap());
        assert_eq!(job.st, "review");
        assert_eq!(app.db.jg(id).unwrap().st, "review");
    }

    #[test]
    fn review_phase_admission_rejects_disallowed_persisted_state() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "repro", "", json!({}), None, 0.0);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(review_phase_admit_tx(&app, &mut job).is_err());
        assert_eq!(job.st, "repro");
        assert_eq!(app.db.jg(id).unwrap().st, "repro");
    }

    #[test]
    fn review_phase_admission_rejects_changed_persisted_job_data() {
        let db = crate::db::Db::mem();
        let id = db.jnew(
            "o/r",
            0,
            "fix",
            "fixture",
            "",
            "fix",
            "",
            json!({"version":"observed"}),
            None,
            0.0,
        );
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();
        app.db.jset(id, &[("d", json!({"version":"changed"}))]);

        assert!(review_phase_admit_tx(&app, &mut job).is_err());
        let persisted = app.db.jg(id).unwrap();
        assert_eq!(job.st, "fix");
        assert_eq!(persisted.st, "fix");
        assert_eq!(persisted.d, json!({"version":"changed"}));
    }

    #[test]
    fn review_phase_admission_persists_verification_feedback_atomically() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();
        job.d["verification_feedback"] = json!("Executed regression proof and repository CI passed.");

        assert!(review_phase_admit_tx(&app, &mut job).unwrap());
        assert_eq!(job.st, "review");
        let persisted = app.db.jg(id).unwrap();
        assert_eq!(persisted.st, "review");
        assert_eq!(
            persisted.d["verification_feedback"],
            "Executed regression proof and repository CI passed."
        );
    }

    #[test]
    fn review_phase_admission_rejects_stale_verification_feedback() {
        let db = crate::db::Db::mem();
        let id = db.jnew(
            "o/r",
            0,
            "fix",
            "fixture",
            "",
            "fix",
            "",
            json!({"verification_feedback":"persisted"}),
            None,
            0.0,
        );
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();
        job.d["verification_feedback"] = json!("stale overwrite");

        assert!(review_phase_admit_tx(&app, &mut job).is_err());
        assert_eq!(job.st, "fix");
        let persisted = app.db.jg(id).unwrap();
        assert_eq!(persisted.st, "fix");
        assert_eq!(persisted.d["verification_feedback"], "persisted");
    }

    #[test]
    fn review_phase_admission_rejects_non_string_verification_feedback() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();
        job.d["verification_feedback"] = json!({"unexpected":"object"});

        assert!(review_phase_admit_tx(&app, &mut job).is_err());
        assert_eq!(job.st, "fix");
        let persisted = app.db.jg(id).unwrap();
        assert_eq!(persisted.st, "fix");
        assert_eq!(persisted.d, json!({}));
    }

    #[test]
    fn submission_phase_admission_persists_allowlisted_transitions_and_retries() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        let admitted = submission_phase_admit_tx(&app, &mut job, SubmissionPhase::Gate).unwrap();
        assert!(matches!(admitted, SubmissionPhaseOutcome::Admitted { ref previous_state } if previous_state == "fix"));
        assert_eq!(job.st, "gate");
        let gate_t1 = app.db.jg(id).unwrap();
        assert_eq!(gate_t1.st, "gate");

        let repeated = submission_phase_admit_tx(&app, &mut job, SubmissionPhase::Gate).unwrap();
        assert!(matches!(repeated, SubmissionPhaseOutcome::Admitted { ref previous_state } if previous_state == "gate"));
        assert_eq!(app.db.jg(id).unwrap().st, "gate");

        let submitted = submission_phase_admit_tx(&app, &mut job, SubmissionPhase::Submit).unwrap();
        assert!(matches!(submitted, SubmissionPhaseOutcome::Admitted { ref previous_state } if previous_state == "gate"));
        assert_eq!(job.st, "submit");
        assert_eq!(app.db.jg(id).unwrap().st, "submit");

        let restarted = submission_phase_admit_tx(&app, &mut job, SubmissionPhase::Gate).unwrap();
        assert!(matches!(restarted, SubmissionPhaseOutcome::Admitted { ref previous_state } if previous_state == "submit"));
        assert_eq!(job.st, "gate");
        assert_eq!(app.db.jg(id).unwrap().st, "gate");
    }

    #[test]
    fn submission_phase_admission_rejects_disallowed_state_and_stale_payload() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "ready", "", json!({"v":1}), None, 0.0);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(submission_phase_admit_tx(&app, &mut job, SubmissionPhase::Gate).is_err());
        assert_eq!(job.st, "ready");
        assert_eq!(app.db.jg(id).unwrap().st, "ready");

        app.db.jset(id, &[("st", json!("fix"))]);
        job = app.db.jg(id).unwrap();
        job.d["v"] = json!(2);
        assert!(submission_phase_admit_tx(&app, &mut job, SubmissionPhase::Gate).is_err());
        assert_eq!(job.st, "fix");
        let persisted = app.db.jg(id).unwrap();
        assert_eq!(persisted.st, "fix");
        assert_eq!(persisted.d, json!({"v":1}));
    }

    #[test]
    fn submission_phase_admission_rolls_back_trigger_mutation_and_cancellation() {
        for trigger_body in [
            "update jobs set st='drop' where id=new.id;",
            "update jobs set prio=prio+1 where id=new.id;",
            "insert or replace into kv(k,v) values('kill:'||new.id,'true');",
        ] {
            let db = crate::db::Db::mem();
            let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
            db.0.lock().unwrap().execute_batch(&format!(
                "create trigger mutate_submission_phase after update of st on jobs
                 when old.id={id} and new.st='gate'
                 begin {trigger_body} end;"
            )).unwrap();
            let app = std::sync::Arc::new(crate::app::App::new(
                db,
                std::env::temp_dir(),
                1,
                "apollo-office".into(),
            ));
            let previous_t1: i64 = app
                .db
                .0
                .lock()
                .unwrap()
                .query_row("select t1 from jobs where id=?", [id], |row| row.get(0))
                .unwrap();
            let mut job = app.db.jg(id).unwrap();

            let outcome = submission_phase_admit_tx(&app, &mut job, SubmissionPhase::Gate);
            if trigger_body.starts_with("update") {
                assert!(outcome.is_err(), "trigger mutation must fail the exact readback");
                assert_eq!(job.st, "fix");
                assert_eq!(app.db.jg(id).unwrap().st, "fix");
                let priority: f64 = app
                    .db
                    .0
                    .lock()
                    .unwrap()
                    .query_row("select prio from jobs where id=?", [id], |row| row.get(0))
                    .unwrap();
                assert_eq!(priority, 0.0);
            } else {
                assert!(matches!(outcome.unwrap(), SubmissionPhaseOutcome::Cancelled));
                assert_eq!(job.st, "fix");
                assert_eq!(app.db.jg(id).unwrap().st, "fix");
                assert_eq!(app.db.n("select count(*) from kv where k=?", pa![format!("kill:{id}")]), 0);
            }
            let persisted_t1: i64 = app
                .db
                .0
                .lock()
                .unwrap()
                .query_row("select t1 from jobs where id=?", [id], |row| row.get(0))
                .unwrap();
            assert_eq!(persisted_t1, previous_t1);
        }
    }

    #[cfg(unix)]
    fn submission_phase_fake_github(directory: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let executable = directory.join("gh");
        let marker = directory.join("github-invocations");
        std::fs::write(&executable, r##"#!/usr/bin/python3
import json
import os
import sys

args = sys.argv[1:]
with open(os.environ["APOLLO_SUBMISSION_PHASE_MARKER"], "a", encoding="utf-8") as marker:
    marker.write(" ".join(args) + "\n")
if args[:2] == ["api", "rate_limit"]:
    print("5000")
elif args[:2] == ["pr", "view"]:
    print(json.dumps({"state": "OPEN"}))
else:
    print("{}")
"##).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        (executable, marker)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gate_phase_write_failure_prevents_github_call_and_recovers() {
        let _provider_env_lock = lock_provider_command_env().await;
        let directory = std::env::temp_dir().join(format!(
            "apollo-gate-admission-{}",
            hex::encode(rand::random::<[u8; 8]>()),
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let (github, marker) = submission_phase_fake_github(&directory);
        let _github_env = EnvVarGuard::set("APOLLO_OFFICE_GH", github.as_os_str());
        let _marker_env = EnvVarGuard::set("APOLLO_SUBMISSION_PHASE_MARKER", marker.as_os_str());
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ssh,dk,raw,on_) values('fixture-gate','',0,1,1)", pa![]);
        let id = db.jnew("o/r", 17, "review", "fixture PR", "", "submit", "", json!({"h":"fixture-gate"}), Some(17), 0.0);
        db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_gate_admission before update of st on jobs
             when old.id={id} and new.st='gate'
             begin select raise(ignore); end;"
        )).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            directory.clone(),
            1,
            "apollo-office".into(),
        ));
        crate::net::down(&app, "gh");
        let mut job = app.db.jg(id).unwrap();

        let rejected = gate(&app, &mut job).await;
        assert!(matches!(&rejected, Err(X::Defer(message)) if message.contains("phase admission")));
        assert!(!marker.exists(), "a failed gate admission must precede GitHub calls");
        assert_eq!(job.st, "submit");
        assert_eq!(app.db.jg(id).unwrap().st, "submit");

        app.db.run("drop trigger ignore_gate_admission", pa![]);
        crate::net::down(&app, "gh");
        gate(&app, &mut job).await.unwrap();
        assert_eq!(job.st, "gate");
        assert_eq!(app.db.jg(id).unwrap().st, "gate");
        let calls = std::fs::read_to_string(&marker).unwrap();
        assert!(calls.contains("api rate_limit"));
        assert!(calls.contains("pr view 17"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn submit_phase_write_failure_prevents_github_call_and_recovers() {
        let _provider_env_lock = lock_provider_command_env().await;
        let directory = std::env::temp_dir().join(format!(
            "apollo-submit-admission-{}",
            hex::encode(rand::random::<[u8; 8]>()),
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let (github, marker) = submission_phase_fake_github(&directory);
        let _github_env = EnvVarGuard::set("APOLLO_OFFICE_GH", github.as_os_str());
        let _marker_env = EnvVarGuard::set("APOLLO_SUBMISSION_PHASE_MARKER", marker.as_os_str());
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ssh,dk,raw,on_) values('fixture-submit','',0,1,1)", pa![]);
        let id = db.jnew(
            "o/r",
            17,
            "review",
            "fixture PR",
            "",
            "gate",
            "",
            json!({"h":"fixture-submit", "source_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "old":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}),
            Some(17),
            0.0,
        );
        db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_submit_admission before update of st on jobs
             when old.id={id} and new.st='submit'
             begin select raise(ignore); end;"
        )).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            directory.clone(),
            1,
            "apollo-office".into(),
        ));
        crate::net::down(&app, "gh");
        let mut job = app.db.jg(id).unwrap();

        let rejected = submit(&app, &mut job).await;
        assert!(matches!(&rejected, Err(X::Defer(message)) if message.contains("phase admission")));
        assert!(!marker.exists(), "a failed submit admission must precede GitHub calls");
        assert_eq!(job.st, "gate");
        assert_eq!(app.db.jg(id).unwrap().st, "gate");

        app.db.run("drop trigger ignore_submit_admission", pa![]);
        crate::net::down(&app, "gh");
        let resumed = submit(&app, &mut job).await;
        assert!(matches!(resumed, Err(X::Drop(reason)) if reason.contains("source HEAD changed")), "mismatched source evidence must not publish");
        assert_eq!(job.st, "submit");
        assert_eq!(app.db.jg(id).unwrap().st, "submit");
        assert!(load_submit_publication(&app.db, &job).unwrap().is_none());
        let calls = std::fs::read_to_string(&marker).unwrap();
        assert!(calls.contains("api rate_limit"));
        assert!(!calls.contains("api -X POST"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn diagnosis_propagates_review_phase_admission_failure() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_review_phase before update of st on jobs
             when old.id={id} and new.st='review'
             begin select raise(ignore); end;"
        )).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();
        let mut report = json!({"title":"review fixture"});

        let result = diagnosis(&app, &mut job, &mut report).await;
        assert!(
            matches!(&result, Err(X::Defer(message)) if message.contains("phase admission")),
            "diagnosis must propagate phase admission failure, got {result:?}"
        );
        assert_eq!(job.st, "fix");
        assert_eq!(app.db.jg(id).unwrap().st, "fix");
    }

    #[test]
    fn review_phase_admission_rolls_back_trigger_mutation() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.0.lock().unwrap().execute_batch(&format!(
            "create trigger mutate_review_phase after update of st on jobs
             when old.id={id} and new.st='review'
             begin update jobs set st='drop' where id=new.id; end;"
        )).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();
        job.d["verification_feedback"] = json!("passed verification");

        assert!(review_phase_admit_tx(&app, &mut job).is_err());
        assert_eq!(job.st, "fix");
        let persisted = app.db.jg(id).unwrap();
        assert_eq!(persisted.st, "fix");
        assert_eq!(persisted.d, json!({}));
    }

    #[test]
    fn review_phase_admission_rolls_back_when_cancelled_during_write() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.0.lock().unwrap().execute_batch(&format!(
            "create trigger cancel_review_phase after update of st on jobs
             when old.id={id} and new.st='review'
             begin insert or replace into kv(k,v) values('kill:{id}','true'); end;"
        )).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(!review_phase_admit_tx(&app, &mut job).unwrap());
        assert_eq!(job.st, "fix");
        assert_eq!(app.db.jg(id).unwrap().st, "fix");
        assert_eq!(app.db.n("select count(*) from kv where k=?", pa![format!("kill:{id}")]), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review_phase_write_failure_prevents_provider_call_and_recovers() {
        let _cli_lock = crate::ai::CLI_TEST_LOCK.lock().await;
        let (app, id, data_dir, _) = staged_fixture();
        app.db.ks("set", &json!({"md":{"reviewer":"codex:"}}));
        let cli = data_dir.join("reviewer-cli");
        let marker = data_dir.join("reviewer-invocations");
        std::fs::write(&cli, r##"#!/usr/bin/python3
import json
import os
import pathlib
import sys

with open(os.environ["APOLLO_REVIEW_PHASE_MARKER"], "a", encoding="utf-8") as marker:
    marker.write("call\n")
args = sys.argv[1:]
answer = json.dumps({"ok": True, "issues": [], "text": {}})
pathlib.Path(args[args.index("-o") + 1]).write_text(answer)
print(json.dumps({"type":"item.completed","item":{"type":"agent_message","text":answer}}))
print(json.dumps({"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":10}}))
"##).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _provider_env_lock = lock_provider_command_env().await;
        let _codex_env = EnvVarGuard::set("APOLLO_OFFICE_CODEX", cli.as_os_str());
        let _marker_env = EnvVarGuard::set("APOLLO_REVIEW_PHASE_MARKER", marker.as_os_str());
        let mut job = app.db.jg(id).unwrap();
        let observed_data = job.d.clone();
        app.db.jset(id, &[("st", json!("ci"))]);

        app.db.jset(id, &[("d", json!({"tampered": true}))]);
        let mut changed_report = json!({"title":"review fixture"});
        let changed_data = review(&app, &mut job, &mut changed_report).await;
        assert!(
            matches!(&changed_data, Err(X::Defer(message)) if message.contains("phase admission")),
            "changed persisted data must defer before provider dispatch, got {changed_data:?}"
        );
        assert!(std::fs::read_to_string(&marker).unwrap_or_default().is_empty());
        assert_eq!(job.d, observed_data);
        assert_eq!(app.db.jg(id).unwrap().d, json!({"tampered": true}));
        app.db.jset(id, &[("d", observed_data)]);
        job.d["verification_feedback"] =
            json!("Executed regression proof and repository CI passed.");

        app.db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_review_phase before update of st on jobs
             when old.id={id} and new.st='review'
             begin select raise(ignore); end;"
        )).unwrap();

        let mut report = json!({"title":"review fixture","cause":"cause","fix":"change"});
        let failed = review(&app, &mut job, &mut report).await;
        assert!(
            matches!(&failed, Err(X::Defer(message)) if message.contains("phase admission")),
            "result={failed:?}"
        );
        assert!(std::fs::read_to_string(&marker).unwrap_or_default().is_empty());
        assert_eq!(job.st, "fix", "failed admission must not change the in-memory job");
        assert_eq!(app.db.jg(id).unwrap().st, "ci", "ignored write must preserve the persisted phase");

        let mut diagnostic_report = report.clone();
        let diagnostic = diagnosis(&app, &mut job, &mut diagnostic_report).await;
        assert!(
            matches!(&diagnostic, Err(X::Defer(message)) if message.contains("phase admission")),
            "diagnosis must propagate phase admission failure, got {diagnostic:?}"
        );
        assert!(std::fs::read_to_string(&marker).unwrap_or_default().is_empty());

        app.db.0.lock().unwrap().execute_batch("drop trigger ignore_review_phase").unwrap();
        let accepted = review(&app, &mut job, &mut report).await.unwrap();
        assert!(accepted.is_empty());
        assert_eq!(app.db.jg(id).unwrap().st, "review");
        assert_eq!(
            app.db.jg(id).unwrap().d["verification_feedback"],
            "Executed regression proof and repository CI passed."
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);

        app.db.run(
            "insert or replace into kv(k,v) values(?,?)",
            pa![format!("kill:{id}"), "true".to_string()],
        );
        let cancelled = review(&app, &mut job, &mut report).await;
        assert!(matches!(cancelled, Err(X::Drop(_))));
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn java_compile_or_loading_failure_is_not_a_regression_proof() {
        let names = vec!["channel_identity".to_string()];
        assert!(judge(
            &names,
            1,
            "BlockedChannelData.java:24: error: cannot find symbol\nchannel_identity",
            0,
            "channel_identity OK"
        )
        .contains("compile or load"));
        assert!(judge(
            &names,
            1,
            "channel_identity java.lang.ClassNotFoundException: BlockedChannelData",
            0,
            "channel_identity OK"
        )
        .contains("compile or load"));
        assert!(judge(
            &names,
            1,
            "channel_identity java.lang.AssertionError: distinct IDs collide",
            0,
            "channel_identity OK"
        )
        .is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn independent_acceptance_rejects_author_tests_green_and_feedback_reaches_fixer() {
        use sha2::{Digest, Sha256};
        let dd = std::env::temp_dir().join(format!(
            "apollo-independent-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let repo = dd.join("work/o__r");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let commit = || {
            git(&["add", "."]);
            git(&[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@localhost",
                "commit",
                "-qm",
                "fixture",
            ]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-q", "-b", "work"]);
        std::fs::write(repo.join("maths.py"), "def add(a,b): return a-b\n").unwrap();
        let base = commit();
        std::fs::write(repo.join("author_test.py"),"from maths import add\nimport sys\nok=add(2,3)==5\nprint('positive_addition', 'PASS' if ok else 'FAIL')\nsys.exit(0 if ok else 1)\n").unwrap();
        commit();
        std::fs::write(repo.join("maths.py"), "def add(a,b): return 5\n").unwrap();
        commit();
        let script="import os,pathlib,runpy\nm=runpy.run_path(str(pathlib.Path(os.environ['APOLLO_SOURCE_ROOT'])/'maths.py'))\nok=m['add'](-2,3)==1\nprint('APOLLO_CHECK:negative_addition:'+('PASS' if ok else 'FAIL'))\nraise SystemExit(0 if ok else 1)\n";
        let frozen = json!({"base":base,"baseline_valid":true,"designer":"fixture-independent-reviewer","checks":["negative_addition"],"script":script});
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"quality_checks":true}));
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)",
            pa![],
        );
        db.run(
            "insert into rp(full,ci) values('o/r','python3 author_test.py')",
            pa![],
        );
        let id = db.jnew(
            "o/r",
            0,
            "fix",
            "addition",
            "",
            "fix",
            "",
            json!({"h":"local","base":base,"br":"work","acceptance":frozen}),
            None,
            0.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            dd.clone(),
            1,
            "apollo-office".into(),
        ));
        let mut job = a.db.jg(id).unwrap();
        let report=json!({"tests":["positive_addition"],"test_cmd":"PYTHONDONTWRITEBYTECODE=1 python3 author_test.py"});
        a.db.0.lock().unwrap().execute_batch("create trigger fault before update on jobs when json_extract(new.d,'$.acceptance_proof.ok') is not null begin select raise(ignore); end").unwrap();
        assert!(matches!(verify(&a,&mut job,&report).await,Err(X::Defer(_))));
        assert!(job.d["acceptance_proof"].is_null());
        assert!(a.db.jg(id).unwrap().d["acceptance_proof"].is_null());
        assert_eq!(job.d["proof"]["b_exit"],0);
        a.db.0.lock().unwrap().execute_batch("drop trigger fault").unwrap();
        let feedback=verify(&a,&mut job,&report).await.unwrap();
        assert_eq!(
            job.d["proof"]["b_exit"], 0,
            "author's tests must really be green"
        );
        assert!(feedback.contains("negative_addition"), "{feedback}");
        assert_eq!(job.d["acceptance_proof"]["ok"], false);
        assert!(fixp(&a, &job, &feedback, "").contains("Independent acceptance rejected"));
        assert_eq!(
            job.d["acceptance_proof"]["run"]["script_sha256"],
            json!(hex::encode(Sha256::digest(script.as_bytes())))
        );
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review_with_several_commits_is_squashed() {
        let dd = std::env::temp_dir().join(format!(
            "apollo-squash-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let repo = dd.join("work/o__r");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let commit = |m: &str| {
            git(&["add", "."]);
            git(&[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@localhost",
                "commit",
                "-qm",
                m,
            ]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-q", "-b", "work"]);
        git(&["config", "user.name", "fixture"]);
        git(&["config", "user.email", "fixture@localhost"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        let base = commit("base");
        std::fs::write(repo.join("a.txt"), "2\n").unwrap();
        commit("Address review");
        std::fs::write(repo.join("b.txt"), "3\n").unwrap();
        commit("more");
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)",
            pa![],
        );
        db.run("insert into rp(full,ci) values('o/r','true')", pa![]);
        let id = db.jnew(
            "o/r",
            1,
            "review",
            "t",
            "",
            "fix",
            "",
            json!({"h":"local","base":base,"br":"work"}),
            Some(1),
            0.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            dd.clone(),
            1,
            "apollo-office".into(),
        ));
        let job = a.db.jg(id).unwrap();
        let fb = vrev(&a, &job, &json!({})).await.unwrap();
        assert_eq!(fb, "");
        assert_eq!(git(&["rev-list", "--count", &format!("{base}..HEAD")]), "1");
        assert_eq!(git(&["log", "-1", "--format=%s"]), "Address review");
        assert_eq!(git(&["show", "HEAD:b.txt"]), "3");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resumed_free_first_submission_without_owner_approval_never_invokes_github() {
        let _provider_env_lock = lock_provider_command_env().await;
        let dd = std::env::temp_dir().join(format!(
            "apollo-publish-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let repo = dd.join("work/o__r");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "work"]);
        std::fs::write(repo.join("file"), "fixture\n").unwrap();
        git(&["add", "file"]);
        git(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@localhost",
            "commit",
            "-qm",
            "base",
        ]);
        let base = git(&["rev-parse", "HEAD"]);
        let marker = dd.join("github-called");
        let gh = dd.join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\nprintf called > {}\nexit 97\n",
                q(&marker.display().to_string())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _github_env = EnvVarGuard::set("APOLLO_OFFICE_GH", gh.as_os_str());
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"free_first":true}));
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)",
            pa![],
        );
        db.run("insert into rp(full,mode) values('o/r','auto')", pa![]);
        let id=db.jnew("o/r",0,"fix","fixture","","ready","resumed",json!({"h":"local","base":base,"br":"work","rs":true,"ap":false,"f":{"title":"Fixture","tests":[],"test_cmd":"true"}}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            dd.clone(),
            1,
            "apollo-office".into(),
        ));
        // Missing and malformed grants, plus an unusable preview base, must
        // all remain held. The fake GitHub executable detects publication.
        for grant in [json!(false), Value::Null, json!("true"), json!(1)] {
            let mut job = a.db.jg(id).unwrap();
            job.d["ap"] = grant;
            job.d["base"] = json!("nonexistent-preview-base");
            a.db.jset(id, &[("st", json!("ready")),("d",job.d.clone())]);
            let mut job = a.db.jg(id).unwrap();
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(2), submit(&a, &mut job)).await;
            assert!(
                !marker.exists(),
                "resuming a job must not invoke GitHub without owner approval"
            );
            assert!(matches!(result,Ok(Err(X::Back(ref reason))) if reason.is_empty()));
            assert_eq!(a.db.jg(id).unwrap().st, "approve");
        }
        std::fs::remove_dir_all(dd).unwrap();
    }
    // ---- staged RED/GREEN two-phase TDD ----

    fn staged_fixture() -> (Ax, i64, std::path::PathBuf, std::path::PathBuf) {
        let dd = std::env::temp_dir().join(format!("apollo-staged-{}", hex::encode(rand::random::<[u8; 8]>())));
        let repo = dd.join("work/o__r");
        std::fs::create_dir_all(repo.join("t")).unwrap();
        let git = {
            let repo = repo.clone();
            move |args: &[&str]| {
                let out = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
                assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }
        };
        // Intentional bug: add subtracts instead of adding.
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 - $2 )); }\n").unwrap();
        std::fs::write(repo.join("t/run.sh"), "e=0\nfor f in t/*_test.sh; do bash \"$f\" || e=1; done\nexit $e\n").unwrap();
        git(&["init", "-q", "-b", "work"]);
        git(&["config", "user.name", "fixture"]);
        git(&["config", "user.email", "fixture@localhost"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let db = crate::db::Db::mem();
        // Pilot config: staged on, allowlisted repo, free-first OFF (required).
        db.ks("set", &json!({"staged_tdd":true,"staged_repos":["o/r"]}));
        db.run("insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)", pa![]);
        // Mandatory GREEN production allowlist for the pilot repo: only add.sh.
        db.run("insert into rp(full,ci,green) values('o/r','bash t/run.sh','^add\\.sh$')", pa![]);
        let id = db.jnew("o/r", 0, "fix", "wrong addition", "", "fix", "", json!({"h":"local","base":base,"br":"work","repro":{"how":"add 2 3 prints -1"}}), None, 0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db, dd.clone(), 1, "apollo-office".into()));
        (a, id, dd, repo)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_publication_rewrite_recovers_partial_reset_and_ignored_receipt() {
        let (a,id,root,repo)=staged_fixture();
        let _cleanup=crate::test_support::TempDirGuard::new(root.clone());
        let git=|args:&[&str]|{
            let out=std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(out.status.success(),"git {args:?}: {}",String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let base=git(&["rev-parse","HEAD"]);
        std::fs::write(repo.join("add.sh"),"add() { echo $(( $1 + $2 )); }\n").unwrap();
        git(&["add","add.sh"]);
        git(&["commit","-qm","fix"]);
        let source=git(&["rev-parse","HEAD"]);
        let tree=git(&["rev-parse","HEAD^{tree}"]);
        let mut job=a.db.jg(id).unwrap();
        job.d["ap"]=json!(true);
        job.d["ci_tree"]=json!(tree);
        job.d["ci_verified_at"]=json!(now());
        a.db.jset(id,&[("st",json!("submit")),("d",job.d.clone())]);
        let mut job=a.db.jg(id).unwrap();
        a.db.0.lock().unwrap().execute_batch("create trigger fault before update on jobs when json_type(new.d,'$.local_rewrite_intent') is not null begin select raise(ignore); end").unwrap();
        assert!(matches!(start_local_rewrite(&a,&mut job,"Fix addition",&[]).await,Err(X::Defer(_))));
        assert_eq!(git(&["rev-parse","HEAD"]),source);
        assert!(job.d.get("local_rewrite_intent").is_none());
        a.db.0.lock().unwrap().execute_batch("drop trigger fault").unwrap();
        start_local_rewrite(&a,&mut job,"Fix addition",&[]).await.unwrap();
        git(&["reset","--soft",&base]);
        recover(&a).unwrap();
        let mut job=a.db.jg(id).unwrap();
        assert_eq!(job.st,"submit");
        std::fs::write(repo.join("untracked"),"do not erase").unwrap();
        assert!(matches!(reconcile_local_rewrite(&a,&mut job).await,Err(X::Defer(_))));
        assert_eq!(git(&["rev-parse","HEAD"]),base);
        std::fs::remove_file(repo.join("untracked")).unwrap();
        a.db.0.lock().unwrap().execute_batch("create trigger fault before update on jobs when json_extract(new.d,'$.sq')=1 begin select raise(ignore); end").unwrap();
        assert!(matches!(reconcile_local_rewrite(&a,&mut job).await,Err(X::Defer(_))));
        let candidate=git(&["rev-parse","HEAD"]);
        assert_ne!(candidate,base);
        assert_eq!(git(&["rev-parse","HEAD^{tree}"]),tree);
        assert!(job.d.get("local_rewrite_intent").is_some());
        assert_ne!(job.d["sq"],true);
        a.db.0.lock().unwrap().execute_batch("drop trigger fault").unwrap();
        recover(&a).unwrap();
        let mut job=a.db.jg(id).unwrap();
        reconcile_local_rewrite(&a,&mut job).await.unwrap();
        assert_eq!(git(&["rev-parse","HEAD"]),candidate);
        assert_eq!(job.d["sq"],true);
        assert_eq!(job.d["publish_tree"],tree);
        assert!(job.d.get("local_rewrite_intent").is_none());
        assert_eq!(a.db.jg(id).unwrap().d,job.d);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pr_preview_is_committed_as_one_checkpoint() {
        let (a, _, root, repo) = staged_fixture();
        let _cleanup = crate::test_support::TempDirGuard::new(root);
        let base = head_sha(&repo);
        let id = a.db.jnew("o/r",12,"review","fixture","","gate","",json!({
            "h":"local","base":base,"br":"work","f":{"title":"preview"},"ap":true
        }),Some(12),0.0);
        let mut job = a.db.jg(id).unwrap();
        let before = job.d.clone();
        a.db.0.lock().unwrap().execute_batch("create trigger fault before update on jobs when json_extract(new.d,'$.pbase') is not null begin select raise(ignore); end").unwrap();
        assert!(matches!(mkbody(&a,&mut job).await,Err(X::Defer(_))));
        assert_eq!(job.d,before);
        assert_eq!(a.db.jg(id).unwrap().d,before);
        a.db.0.lock().unwrap().execute_batch("drop trigger fault").unwrap();
        mkbody(&a,&mut job).await.unwrap();
        assert_eq!(job.d["pt"],"preview");
        assert_eq!(job.d["pbase"],base);
        assert!(job.d["pb"].is_string());
        assert!(job.d["df"].is_string());
        assert_eq!(job.d["ap"],true);
        assert_eq!(a.db.jg(id).unwrap().d,job.d);
    }

    #[tokio::test]
    async fn silent_worker_failure_defers_once_without_replaying_command() {
        let (a, id, dd, repo) = staged_fixture();
        let _cleanup = crate::test_support::TempDirGuard::new(dd);
        let job = a.db.jg(id).unwrap();
        let head = ok(&a, &job, "git rev-parse HEAD", 60).await.unwrap();
        assert_eq!(head, job.s("base"));
        // Simulate an ambiguous response after an actual local side effect.
        // The previous wrapper dispatched this command three times.
        let result = ok(&a, &job, "printf x >> attempts.txt; exit 1", 60).await;
        assert!(matches!(result, Err(X::Defer(reason)) if reason.contains("outcome unavailable")));
        assert_eq!(std::fs::read_to_string(repo.join("attempts.txt")).unwrap(), "x");
        let observed = a.db.observe_retry(id).unwrap();
        let mut deferred = observed.job.clone();
        let delay = deferred_delay(&mut deferred, false, false, false);
        let deadline = now() + delay;
        a.db.defer_host_retry(&observed, &deferred, deadline, "worker command outcome unavailable").unwrap();
        let saved = a.db.jg(id).unwrap();
        assert_eq!(saved.st, "ready");
        assert_eq!(saved.d["deferred_checkpoint"], "prep");
        assert_eq!(saved.s("br"), job.s("br"));
        assert_eq!(ok(&a, &saved, "git rev-parse HEAD", 60).await.unwrap(), head);
        assert_eq!(std::fs::read_to_string(repo.join("attempts.txt")).unwrap(), "x");
        assert!(!a.db.schedule_eligible(id, "o/r", deadline - 1).unwrap());
        assert!(a.db.schedule_eligible(id, "o/r", deadline).unwrap());
        // A genuine Git rejection remains a failure, not a fake success.
        let rejected = ok(&a, &saved, "git rev-parse --verify refs/heads/does-not-exist", 60).await;
        assert!(matches!(rejected, Err(X::E(_))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_verification_logs_are_isolated_for_concurrent_jobs_with_same_id() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (app_a, id_a, data_dir_a, _) = staged_fixture();
        let (app_b, id_b, data_dir_b, _) = staged_fixture();
        assert_eq!(id_a, id_b, "independent in-memory databases reuse job IDs");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let barrier = tokio::spawn(async move {
            let mut clients = Vec::new();
            for _ in 0..2 {
                let (mut client, _) = listener.accept().await.unwrap();
                let mut label = [0_u8; 1];
                client.read_exact(&mut label).await.unwrap();
                clients.push((client, label[0]));
            }
            assert_ne!(clients[0].1, clients[1].1);
            for (mut client, _) in clients {
                client.write_all(&[1]).await.unwrap();
            }
        });

        let command = |label: &str| {
            let script = format!(
                "import socket; client=socket.create_connection(('127.0.0.1',{port})); client.sendall(b'{label}'); client.recv(1); client.close()"
            );
            format!(
                "printf '%s\\n' {}; python3 -c {}",
                q(&format!("APOLLO_STAGED_LOG_{label}")),
                q(&script)
            )
        };
        let command_a = command("A");
        let command_b = command("B");
        let job_a = app_a.db.jg(id_a).unwrap();
        let job_b = app_b.db.jg(id_b).unwrap();
        let runs = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(
                run_t(&app_a, &job_a, "HEAD", &command_a, &[]),
                run_t(&app_b, &job_b, "HEAD", &command_b, &[])
            )
        })
        .await;
        let (result_a, result_b) = match runs {
            Ok(results) => results,
            Err(error) => {
                barrier.abort();
                let _ = std::fs::remove_dir_all(&data_dir_a);
                let _ = std::fs::remove_dir_all(&data_dir_b);
                panic!("concurrent verification did not finish: {error}");
            }
        };
        let barrier_result = barrier.await;
        let cleanup_a = std::fs::remove_dir_all(&data_dir_a);
        let cleanup_b = std::fs::remove_dir_all(&data_dir_b);

        assert!(barrier_result.is_ok(), "barrier task failed: {barrier_result:?}");
        assert!(cleanup_a.is_ok(), "fixture A cleanup failed: {cleanup_a:?}");
        assert!(cleanup_b.is_ok(), "fixture B cleanup failed: {cleanup_b:?}");
        assert_eq!(result_a.0, 0, "{}", result_a.1);
        assert_eq!(result_b.0, 0, "{}", result_b.1);
        assert!(result_a.1.contains("APOLLO_STAGED_LOG_A"), "{}", result_a.1);
        assert!(!result_a.1.contains("APOLLO_STAGED_LOG_B"), "{}", result_a.1);
        assert!(result_b.1.contains("APOLLO_STAGED_LOG_B"), "{}", result_b.1);
        assert!(!result_b.1.contains("APOLLO_STAGED_LOG_A"), "{}", result_b.1);
    }

    #[test]
    fn fix_attempt_start_rolls_back_interrupted_rows_when_insert_is_ignored() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.jset(id, &[("st", json!("repro"))]);
        let old_started = crate::db::now() - 1_000;
        let old_attempt = db.run(
            "insert into fix_attempts(job,attempt,model,started) values(?,1,'codex:',?)",
            pa![id, old_started],
        );
        assert!(old_attempt > 0);
        db.0.lock().unwrap().execute_batch(
            "create trigger ignore_fix_attempt_insert before insert on fix_attempts
             begin select raise(ignore); end;",
        ).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(fix_attempt_start(&app, &mut job, 2, "codex:").is_err());
        assert_eq!(app.db.jg(id).unwrap().st, "repro");

        let persisted: (Option<i64>, Option<i64>, String, String) = app.db.0.lock().unwrap().query_row(
            "select finished,elapsed_ms,outcome,gate from fix_attempts where id=?",
            [old_attempt],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(persisted, (None, None, "running".into(), "".into()));
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 1);

        app.db.run("drop trigger ignore_fix_attempt_insert", pa![]);
        let (new_attempt, new_started) = fix_attempt_start(&app, &mut job, 2, "codex:").unwrap();
        assert!(new_attempt > old_attempt && new_started > 0);
        let attempts = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].outcome, "interrupted");
        assert_eq!(attempts[1].outcome, "running");
        assert_eq!(app.db.jg(id).unwrap().st, "fix");
    }

    #[test]
    fn fix_attempt_start_rolls_back_trigger_mutation() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.jset(id, &[("st", json!("repro"))]);
        db.0.lock().unwrap().execute_batch(
            "create trigger mutate_fix_attempt_receipt after insert on fix_attempts
             begin update fix_attempts set outcome='failed' where id=new.id; end;",
        ).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(fix_attempt_start(&app, &mut job, 1, "codex:").is_err());
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);
        assert_eq!(app.db.jg(id).unwrap().st, "repro");
    }

    #[test]
    fn fix_attempt_start_rejects_unprepared_fix_job() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.jset(id, &[("st", json!("ready"))]);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(fix_attempt_start(&app, &mut job, 1, "codex:").is_err());
        assert_eq!(app.db.jg(id).unwrap().st, "ready");
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);
    }

    #[test]
    fn fix_attempt_start_uses_persisted_phase_when_job_snapshot_is_stale() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "ready", "", json!({}), None, 0.0);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();
        app.db.jset(id, &[("st", json!("repro"))]);

        let (attempt, started) = fix_attempt_start(&app, &mut job, 1, "codex:").unwrap();
        assert!(attempt > 0 && started > 0);
        assert_eq!(job.st, "fix");
        assert_eq!(app.db.jg(id).unwrap().st, "fix");
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 1);
    }

    #[test]
    fn fix_attempt_start_rolls_back_cross_table_job_mutation() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.jset(id, &[("st", json!("repro"))]);
        db.0.lock().unwrap().execute_batch(
            "create trigger mutate_job_after_fix_attempt after insert on fix_attempts
             begin update jobs set st='drop' where id=new.job; end;",
        ).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(fix_attempt_start(&app, &mut job, 1, "codex:").is_err());
        assert_eq!(app.db.jg(id).unwrap().st, "repro");
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);
    }

    #[test]
    fn fix_attempt_start_rejects_receipts_injected_by_phase_trigger() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.jset(id, &[("st", json!("repro"))]);
        db.0.lock().unwrap().execute_batch(
            "create trigger inject_attempt_after_phase after update on jobs
             when old.id>0 and new.st='fix'
             begin insert into fix_attempts(job,attempt,model,started) values(new.id,1,'trigger',1); end;",
        ).unwrap();
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();

        assert!(fix_attempt_start(&app, &mut job, 1, "codex:").is_err());
        assert_eq!(app.db.jg(id).unwrap().st, "repro");
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);
    }

    #[test]
    fn fix_attempt_start_returns_database_error_when_ledger_is_unavailable() {
        let db = crate::db::Db::mem();
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.jset(id, &[("st", json!("repro"))]);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut job = app.db.jg(id).unwrap();
        app.db.0.lock().unwrap().execute_batch("drop table fix_attempts").unwrap();

        assert!(fix_attempt_start(&app, &mut job, 1, "codex:").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fixer_does_not_dispatch_model_when_attempt_receipt_is_ignored() {
        let (app, id, data_dir, _) = staged_fixture();
        app.db.jset(id, &[("st", json!("repro"))]);
        let mut job = app.db.jg(id).unwrap();
        app.sim.lock().unwrap().push_back(json!({
            "title": "Repair addition",
            "cause": "addition subtracts",
            "fix": "add the operands"
        }));
        app.db.0.lock().unwrap().execute_batch(
            "create trigger ignore_fix_attempt_insert before insert on fix_attempts
             begin select raise(ignore); end;",
        ).unwrap();

        let result = fix(&app, &mut job, String::new(), 0).await;
        let remaining_simulated_responses = app.sim.lock().unwrap().len();

        assert!(
            matches!(&result, Err(X::Defer(message)) if message.contains("attempt reservation failed")),
            "result={result:?}"
        );
        assert_eq!(remaining_simulated_responses, 1, "Fixer must not be invoked before its attempt receipt is durable");
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);
        assert_eq!(app.db.jg(id).unwrap().st, "repro");
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fixer_does_not_dispatch_model_when_phase_transition_is_ignored() {
        let (app, id, data_dir, _) = staged_fixture();
        app.db.jset(id, &[("st", json!("repro"))]);
        app.db
            .ks("set", &json!({"staged_tdd":false,"free_first":false,"md":{"fixer":"codex:"}}));
        let cli = data_dir.join("fixer-cli");
        let marker = data_dir.join("fixer-invocations");
        std::fs::write(&cli, r##"#!/usr/bin/python3
import os

with open(os.environ["APOLLO_FIXTURE_FIXER_MARKER"], "a", encoding="utf-8") as marker:
    marker.write("call\n")
print('{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}')
"##).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _provider_env_lock = lock_provider_command_env().await;
        let _codex_env = EnvVarGuard::set("APOLLO_OFFICE_CODEX", cli.as_os_str());
        let _marker_env = EnvVarGuard::set("APOLLO_FIXTURE_FIXER_MARKER", marker.as_os_str());
        let _free_first_env = EnvVarGuard::set("APOLLO_OFFICE_FREE_FIRST", std::ffi::OsStr::new("0"));
        app.db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_fix_phase_transition before update on jobs
             when old.id={id} and new.st='fix' begin select raise(ignore); end;"
        )).unwrap();
        let mut job = app.db.jg(id).unwrap();

        let result = fix(&app, &mut job, String::new(), 0).await;
        let invocations = std::fs::read_to_string(&marker).unwrap_or_default();
        let persisted = app.db.jg(id).unwrap();

        assert!(
            matches!(&result, Err(X::Defer(message)) if message.contains("attempt reservation failed")),
            "result={result:?}"
        );
        assert!(invocations.is_empty(), "provider must not run before the phase and attempt receipt are durable");
        assert_eq!(persisted.st, "repro", "ignored phase transition must roll back");
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incomplete_provider_usage_stops_pipeline_fallbacks() {
        let _cli_lock = crate::ai::CLI_TEST_LOCK.lock().await;
        let _provider_env_lock = lock_provider_command_env().await;
        let _free_first_env = EnvVarGuard::set("APOLLO_OFFICE_FREE_FIRST", std::ffi::OsStr::new("0"));
        let _quality_env = EnvVarGuard::set("APOLLO_OFFICE_QUALITY_CHECKS", std::ffi::OsStr::new("0"));
        let _opencode_env = EnvVarGuard::set("APOLLO_OFFICE_OPENCODE_AUTHORS", std::ffi::OsStr::new(""));

        for role in ["repro", "fixer-paused", "fixer-incomplete", "reviewer", "diagnosis"] {
            let (app, id, data_dir, _) = staged_fixture();
            let cleanup = TempDirGuard::new(data_dir.clone());
            app.db.ks("set", &json!({
                "staged_tdd":false,"free_first":role!="fixer-incomplete","quality_checks":false,
                "tokday":0,"budday":0,"md":{"fixer":"codex:","big":"codex:"}
            }));
            let approvals = data_dir.join("absent-approvals.json");
            let _approvals_env = EnvVarGuard::set("APOLLO_OFFICE_FREE_APPROVALS", approvals.as_os_str());
            let marker = data_dir.join("provider-invocations");
            let _marker_env = EnvVarGuard::set("APOLLO_FIXTURE_DEFER_MARKER", marker.as_os_str());
            let codex = data_dir.join("codex-fixture");
            let claude = data_dir.join("claude-fixture");
            for cli in [&codex, &claude] {
                std::fs::write(cli, r##"#!/usr/bin/python3
import os, pathlib, sys
sys.stdin.read()
with open(os.environ["APOLLO_FIXTURE_DEFER_MARKER"], "a", encoding="utf-8") as marker:
    marker.write(pathlib.Path(sys.argv[0]).name + "\n")
print('{"type":"turn.completed","usage":{}}', flush=True)
"##).unwrap();
                std::fs::set_permissions(cli, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let _codex_env = EnvVarGuard::set("APOLLO_OFFICE_CODEX", codex.as_os_str());
            let _claude_env = EnvVarGuard::set("APOLLO_OFFICE_CLAUDE", claude.as_os_str());
            let phase = if matches!(role, "reviewer" | "diagnosis") { "ci" } else { "repro" };
            app.db.jset(id, &[("st", json!(phase))]);
            if role == "fixer-paused" {
                app.db.ks("man", &json!(true));
                app.lv.lock().unwrap().o.man = true;
            }
            let mut job = app.db.jg(id).unwrap();
            let mut report = json!({"title":"fixture review"});
            let result = match role {
                "repro" => repro(&app, &mut job).await,
                "fixer-paused" | "fixer-incomplete" => fix(&app, &mut job, String::new(), 0).await.map(|_| ()),
                "reviewer" => review(&app, &mut job, &mut report).await.map(|_| ()),
                "diagnosis" => diagnosis(&app, &mut job, &mut report).await.map(|_| ()),
                _ => unreachable!(),
            };
            let paused = role == "fixer-paused";
            let expected_reason = if paused { "office manually paused" } else { "provider usage is incomplete" };
            assert!(
                matches!(&result, Err(X::Defer(reason)) if reason.contains(expected_reason)),
                "{role}: {result:?}"
            );
            if paused {
                assert!(!marker.exists());
            } else {
                assert_eq!(std::fs::read_to_string(&marker).unwrap(), "codex-fixture\n", "{role}");
            }
            let expected_cost = if paused { 0 } else { 1 };
            assert_eq!(app.db.try_n("select count(*) from cost where state='uncertain' and usage_complete=0", pa![]).unwrap(), expected_cost);
            assert_eq!(app.db.try_n("select count(*) from cost", pa![]).unwrap(), expected_cost);
            assert_eq!(app.db.try_n("select count(*) from tok", pa![]).unwrap(), 0);
            let expected_routes = match role { "repro" => 3, "fixer-incomplete" => 0, _ => 1 };
            assert_eq!(app.db.try_n("select count(*) from kv where k glob 'routing:*'", pa![]).unwrap(), expected_routes);
            if role.starts_with("fixer-") {
                let attempts = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();
                assert_eq!(attempts.len(), 1);
                if !paused {
                    assert_eq!(attempts[0].model, "codex:");
                }
                assert_eq!(attempts[0].outcome, "interrupted");
                assert!(attempts[0].finished.is_some());
            }
            let persisted = app.db.jg(id).unwrap();
            assert_ne!(persisted.st, "drop", "{role}");
            assert!(persisted.d["last_review"].is_null());
            assert!(persisted.d["last_diagnosis"].is_null());
            std::mem::drop(app);
            cleanup.cleanup().unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fixer_defers_before_next_model_when_attempt_finish_is_ignored() {
        let (app, id, data_dir, _) = staged_fixture();
        app.db.jset(id, &[("st", json!("repro"))]);
        app.db.ks("set", &json!({"staged_tdd":false,"free_first":false,"md":{"fixer":"codex:"}}));
        let cli = data_dir.join("fixer-cli");
        let invocations = data_dir.join("fixer-invocations");
        std::fs::write(&cli, r##"#!/usr/bin/python3
import json, os, pathlib, sys

with open(os.environ["APOLLO_FIXTURE_FIXER_MARKER"], "a", encoding="utf-8") as marker:
    marker.write("call\n")
args = sys.argv[1:]
answer = "null"
pathlib.Path(args[args.index("-o") + 1]).write_text(answer, encoding="utf-8")
print(json.dumps({"type":"item.completed","item":{"type":"agent_message","text":answer}}))
print(json.dumps({"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":10}}))
"##).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _provider_env_lock = lock_provider_command_env().await;
        let _codex_env = EnvVarGuard::set("APOLLO_OFFICE_CODEX", cli.as_os_str());
        let _marker_env = EnvVarGuard::set("APOLLO_FIXTURE_FIXER_MARKER", invocations.as_os_str());
        let _free_first_env = EnvVarGuard::set("APOLLO_OFFICE_FREE_FIRST", std::ffi::OsStr::new("0"));
        app.db.0.lock().unwrap().execute_batch(
            "create trigger ignore_fix_attempt_rejection before update on fix_attempts
             when new.outcome='rejected' begin select raise(ignore); end;",
        ).unwrap();
        let mut job = app.db.jg(id).unwrap();

        let result = fix(&app, &mut job, String::new(), 0).await;
        let model_invocations = std::fs::read_to_string(&invocations).unwrap_or_default();
        let attempts = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();

        assert!(matches!(result, Err(X::Defer(_))), "result={result:?}");
        assert_eq!(model_invocations.lines().count(), 1, "a failed receipt must stop the retry loop");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].outcome, "running");
        assert!(attempts[0].finished.is_none());
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn adaptive_fix_persists_route_before_dispatch_and_uses_history_selected_model() {
        use std::os::unix::fs::PermissionsExt;

        let _cli_lock = crate::ai::CLI_TEST_LOCK.lock().await;
        let (app, id, data_dir, _) = staged_fixture();
        let data_dir_cleanup = TempDirGuard::new(data_dir.clone());
        let settings = json!({
            "staged_tdd": false,
            "free_first": false,
            "adaptive_routing": true,
            "big": true,
            "md": {
                "fixer": "codex:gpt-5.6",
                "big": "codex:gpt-6",
                "reviewer": "cc:haiku"
            }
        });
        app.db.ks("set", &settings);
        app.db.jset(id, &[("st", json!("repro"))]);
        let at = crate::db::now();
        let started = at.saturating_sub(2_000);
        let finished = at.saturating_sub(1_000);
        for (model, accepted) in [
            ("codex:gpt-5.6", false),
            ("codex:gpt-5.6", false),
            ("codex:gpt-5.6", false),
            ("codex:gpt-5.6", false),
            ("codex:gpt-5.6", true),
            ("codex:gpt-6", true),
            ("codex:gpt-6", true),
            ("codex:gpt-6", true),
            ("codex:gpt-6", true),
            ("codex:gpt-6", true),
        ] {
            let history_job = app.db.jnew(
                "o/r",
                1,
                "fix",
                "historical fix",
                "",
                "done",
                "",
                json!({}),
                None,
                0.0,
            );
            app.db.run(
                "insert into fix_attempts(job,attempt,model,started,finished,outcome) values(?,1,?,?,?,?)",
                pa![
                    history_job,
                    model.to_string(),
                    started,
                    finished,
                    if accepted { "accepted" } else { "rejected" }.to_string()
                ],
            );
        }

        let cli = data_dir.join("adaptive-codex-cli");
        let marker = data_dir.join("adaptive-model-dispatches");
        std::fs::write(
            &cli,
            r##"#!/usr/bin/python3
import json, os, sys

args = sys.argv[1:]
model = args[args.index("-m") + 1]
with open(os.environ["APOLLO_FIXTURE_ADAPTIVE_MODEL_MARKER"], "a", encoding="utf-8") as marker:
    marker.write(model + "\n")
answer = json.dumps({"give_up": "stop after recording the selected route"})
print(json.dumps({"type": "item.completed", "item": {"type": "agent_message", "text": answer}}))
print(json.dumps({"type": "turn.completed", "usage": {"input_tokens": 10, "output_tokens": 5}}))
"##,
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _provider_env_lock = lock_provider_command_env().await;
        let _codex_env = EnvVarGuard::set("APOLLO_OFFICE_CODEX", cli.as_os_str());
        let _marker_env =
            EnvVarGuard::set("APOLLO_FIXTURE_ADAPTIVE_MODEL_MARKER", marker.as_os_str());
        let _free_first_env =
            EnvVarGuard::set("APOLLO_OFFICE_FREE_FIRST", std::ffi::OsStr::new("0"));

        app.db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_adaptive_route before update on jobs
             when old.id={id} and new.d<>old.d
             and json_type(new.d,'$.adaptive_route')='object'
             begin select raise(ignore); end;"
        )).unwrap();
        let mut blocked_job = app.db.jg(id).unwrap();
        let blocked = fix(&app, &mut blocked_job, String::new(), 0).await;
        let blocked_job = app.db.jg(id).unwrap();
        assert!(
            matches!(&blocked, Err(X::Defer(message)) if message.contains("attempt reservation failed")),
            "result={blocked:?}"
        );
        assert!(!marker.exists(), "provider dispatch must wait for durable route evidence");
        assert_eq!(blocked_job.st, "repro", "failed route persistence must roll back admission");
        assert!(blocked_job.d["adaptive_route"].is_null());
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);

        app.db.run("drop trigger ignore_adaptive_route", pa![]);
        // The route and receipt must commit together. Rejecting the receipt
        // after the route update must roll back both, including the live job.
        app.db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_adaptive_attempt before insert on fix_attempts
             when new.job={id} begin select raise(ignore); end;"
        )).unwrap();
        let mut refused_job = app.db.jg(id).unwrap();
        let before = refused_job.d.clone();
        let refused = fix(&app, &mut refused_job, String::new(), 0).await;
        assert!(matches!(&refused, Err(X::Defer(message)) if message.contains("attempt reservation failed")), "result={refused:?}");
        assert!(!marker.exists());
        assert_eq!(refused_job.d, before);
        assert_eq!(app.db.jg(id).unwrap().d, before);
        assert_eq!(app.db.jg(id).unwrap().st, "repro");
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);
        assert_eq!(app.db.n("select count(*) from cost where job=?", pa![id]), 0);
        app.db.run("drop trigger ignore_adaptive_attempt", pa![]);
        let mut recovered_job = app.db.jg(id).unwrap();
        let recovered = fix(&app, &mut recovered_job, String::new(), 0).await;
        let dispatched = std::fs::read_to_string(&marker).unwrap();
        let persisted = app.db.jg(id).unwrap();
        let attempts = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();

        assert!(matches!(recovered, Err(X::Drop(_))), "result={recovered:?}");
        assert_eq!(dispatched.lines().collect::<Vec<_>>(), vec!["gpt-6"]);
        assert_eq!(persisted.d["adaptive_route"]["model"], "codex:gpt-6");
        assert_eq!(persisted.d["adaptive_route"]["reason"], "historical_first_pass");
        assert_eq!(persisted.d["adaptive_route"]["history_evaluated"], true);
        assert_eq!(persisted.d["adaptive_route"]["samples"].as_array().unwrap().len(), 2);
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].model, "codex:gpt-6");
        assert_eq!(attempts[0].outcome, "rejected");
        assert_eq!(attempts[0].gate, "output");
        data_dir_cleanup.cleanup().unwrap();
    }

    fn fix_attempt_fixture() -> (Ax, i64) {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,ci) values('o/r','')", pa![]);
        let id = db.jnew("o/r", 0, "fix", "fixture", "", "fix", "", json!({}), None, 0.0);
        db.jset(id, &[("st", json!("review"))]);
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        (app, id)
    }

    #[test]
    fn fix_attempt_finish_fails_closed_when_update_is_ignored_and_recovers() {
        let (app, id) = fix_attempt_fixture();
        let mut job = app.db.jg(id).unwrap();
        let (attempt, started) = fix_attempt_start(&app, &mut job, 1, "codex:").unwrap();
        app.db
            .0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_fix_attempt_rejection before update on fix_attempts
                 when new.outcome='rejected' begin select raise(ignore); end;",
            )
            .unwrap();

        let failed = fix_attempt_finish(&app, id, attempt, started, "rejected", "output");
        let receipt = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();
        assert!(matches!(failed, Err(X::Defer(_))), "result={failed:?}");
        assert_eq!(receipt.len(), 1);
        assert_eq!(receipt[0].outcome, "running");
        assert!(receipt[0].finished.is_none());

        app.db.run("drop trigger ignore_fix_attempt_rejection", pa![]);
        fix_attempt_finish(&app, id, attempt, started, "rejected", "output").unwrap();
        let receipt = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();
        assert_eq!(receipt[0].outcome, "rejected");
        assert!(receipt[0].finished.is_some());
    }

    #[test]
    fn nonstaged_acceptance_rolls_back_ignored_job_write_and_recovers() {
        let (app, id) = fix_attempt_fixture();
        let mut job = app.db.jg(id).unwrap();
        let (attempt, started) = fix_attempt_start(&app, &mut job, 1, "codex:").unwrap();
        app.db.jset(id, &[("st", json!("review"))]);
        let result = json!({"title":"accepted result","cause":"cause","fix":"change"});
        app.db.0.lock().unwrap().execute_batch(&format!(
            "create trigger ignore_accepted_job before update on jobs
             when old.id={id} and json_extract(new.d,'$.f.title')='accepted result'
             begin select raise(ignore); end;"
        )).unwrap();

        let failed = finish_fix_acceptance(&app, &mut job, &result, false, Some((attempt, started)));
        let persisted = app.db.jg(id).unwrap();
        let receipt = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();

        assert!(matches!(failed, Err(X::Defer(_))), "result={failed:?}");
        assert!(persisted.d["f"].is_null());
        assert_eq!(receipt.len(), 1);
        assert_eq!(receipt[0].outcome, "running");
        assert!(receipt[0].finished.is_none());

        app.db.run("drop trigger ignore_accepted_job", pa![]);
        let mut retry = app.db.jg(id).unwrap();
        finish_fix_acceptance(&app, &mut retry, &result, false, Some((attempt, started))).unwrap();
        let accepted = app.db.jg(id).unwrap();
        let receipt = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();
        assert_eq!(accepted.d["f"], result);
        assert_eq!(receipt[0].outcome, "accepted");
        assert!(receipt[0].finished.is_some());
    }

    #[test]
    fn nonstaged_acceptance_rejects_cross_table_receipt_mutation() {
        let (app, id) = fix_attempt_fixture();
        let mut job = app.db.jg(id).unwrap();
        let (attempt, started) = fix_attempt_start(&app, &mut job, 1, "codex:").unwrap();
        app.db.jset(id, &[("st", json!("review"))]);
        let result = json!({"title":"accepted result","cause":"cause","fix":"change"});
        app.db.0.lock().unwrap().execute_batch(&format!(
            "create trigger mutate_receipt_after_acceptance after update on jobs
             when old.id={id} and json_extract(new.d,'$.f.title')='accepted result'
             begin update fix_attempts set outcome='failed' where id={attempt}; end;"
        )).unwrap();

        let failed = finish_fix_acceptance(&app, &mut job, &result, false, Some((attempt, started)));
        let persisted = app.db.jg(id).unwrap();
        let receipt = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();

        assert!(matches!(failed, Err(X::Defer(_))), "result={failed:?}");
        assert!(persisted.d["f"].is_null());
        assert_eq!(receipt[0].outcome, "running");
        assert!(receipt[0].finished.is_none());

        app.db.run("drop trigger mutate_receipt_after_acceptance", pa![]);
        let mut retry = app.db.jg(id).unwrap();
        finish_fix_acceptance(&app, &mut retry, &result, false, Some((attempt, started))).unwrap();
        let accepted = app.db.jg(id).unwrap();
        let receipt = fix_attempt_rows(&app.db.0.lock().unwrap(), id).unwrap();
        assert_eq!(accepted.d["f"], result);
        assert_eq!(receipt[0].outcome, "accepted");
        assert!(receipt[0].finished.is_some());
    }

    #[test]
    fn nonstaged_legacy_acceptance_without_attempt_history_still_succeeds() {
        let (app, id) = fix_attempt_fixture();
        let mut job = app.db.jg(id).unwrap();
        let result = json!({"title":"legacy accepted result","cause":"cause","fix":"change"});

        finish_fix_acceptance(&app, &mut job, &result, false, None).unwrap();

        let accepted = app.db.jg(id).unwrap();
        assert_eq!(accepted.d["f"], result);
        assert_eq!(app.db.n("select count(*) from fix_attempts where job=?", pa![id]), 0);
    }

    // Direct RED tests must establish the same persisted checkpoint as staged_author.
    #[cfg(unix)]
    async fn red_fixture_commit(a: &Ax, job: &mut Job, tc: &str, tests: &[String], title: &str) -> R<Option<String>> {
        persist_red_precommit(&a.db, job, "staged_red", json!({"test_cmd":tc,"tests":tests,"title":title,"stage":"pending"})).unwrap();
        red_commit(a, job, tc, tests, title).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn red_commit_does_not_change_head_when_evidence_write_fails() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let tc = "bash t/run.sh";
        let tests = vec!["sum".to_string()];
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        persist_red_precommit(&a.db, &mut job, "staged_red", json!({"test_cmd":tc,"tests":tests,"title":"t","stage":"pending"})).unwrap();
        a.db.0.lock().unwrap().execute_batch("create trigger fault before update on jobs begin select raise(ignore); end").unwrap();
        assert!(matches!(red_commit(&a, &mut job, tc, &tests, "t").await, Err(X::Defer(_))));
        let git = || String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse","HEAD"]).current_dir(&repo).output().unwrap().stdout).trim().to_string();
        assert_eq!(git(), base);
        assert!(a.db.jg(id).unwrap().d["red_output"].is_null());
        a.db.run("drop trigger fault", pa![]);
        assert!(red_commit(&a, &mut job, tc, &tests, "t").await.unwrap().is_none());
        assert_ne!(git(), base);
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_provider_budget_defers_red_and_green_without_resetting_checkpoint() {
        for phase in ["red","green"] {
            let (a,id,dd,repo) = staged_fixture();
            let mut job = a.db.jg(id).unwrap();
            let base = job.s("base");
            if phase == "green" {
                std::fs::write(repo.join("t/sum_test.sh"),RED_FAIL).unwrap();
                assert!(red_fixture_commit(&a,&mut job,"bash t/run.sh",&["sum".into()],"cover sum").await.unwrap().is_none());
                let red = head_sha(&repo);
                persist_staged_handoff(&a.db,&mut job,&[("staged_red",json!({
                    "stage":"committed","test_commit":red,"test_cmd":"bash t/run.sh",
                    "tests":["sum"],"red_files":["t/sum_test.sh"],"title":"cover sum"
                }))]).unwrap();
            }
            let head = head_sha(&repo);
            a.db.run("update rp set bud=1 where full='o/r'",pa![]);
            a.db.run("insert into cost(day,repo,sub,usd) values(?,'o/r',0,1.0)",pa![crate::db::day()]);
            let ledger = a.db.try_all("select * from cost",pa![]).unwrap();
            let mut feedback = String::new();
            let result = staged_author(&a,&mut job,&mut feedback,"codex:").await;
            assert!(matches!(result,Err(X::Defer(reason)) if reason.contains("daily budget")), "{phase}");
            assert_eq!(head_sha(&repo),head);
            assert_eq!(a.db.try_all("select * from cost",pa![]).unwrap(),ledger);
            let observed = a.db.observe_retry(id).unwrap();
            let mut retry = observed.job.clone();
            let delay = deferred_delay(&mut retry,false,false,false);
            a.db.defer_host_retry(&observed,&retry,now()+delay,"budget").unwrap();
            let mut saved = a.db.jg(id).unwrap();
            assert_eq!(saved.d["rp"],true);
            assert_eq!(saved.d["deferred_checkpoint"],"prep");
            assert!(restore_prepared_checkout(&a,&mut saved).await.unwrap());
            assert_eq!(saved.st,"repro");
            assert_eq!(head_sha(&repo),head);
            assert_eq!(saved.s("base"),base);
            if phase=="green" {
                assert_eq!(saved.d["staged_red"]["test_commit"],head);
            }
            std::fs::remove_dir_all(dd).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rebase_intent_reconciles_real_git_finish_without_replaying() {
        let (a, _, dd, repo) = staged_fixture();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let original = head_sha(&repo);
        std::fs::write(repo.join("work.txt"), "work").unwrap();
        git(&["add", "work.txt"]);
        git(&["commit", "-qm", "work"]);
        let source = head_sha(&repo);
        git(&["checkout", "-qb", "main", &original]);
        std::fs::write(repo.join("main.txt"), "main").unwrap();
        git(&["add", "main.txt"]);
        git(&["commit", "-qm", "main"]);
        let target = head_sha(&repo);
        git(&["update-ref", "refs/remotes/origin/main", &target]);
        git(&["checkout", "-q", "work"]);
        let id = a.db.jnew("o/r", 12, "rebase", "fixture", "", "ready", "", json!({
            "h":"local","br":"work","base":source,"old":source,"head":"o/r","mn":"main","ap":true
        }), Some(12), 0.0);
        let mut job = a.db.jg(id).unwrap();
        start_rebase_intent(&a,&mut job,&target).await.unwrap();
        assert_eq!(observe_local_rebase(&a,&job,&target).await.unwrap(),RebaseLocalState::NotStarted);
        // Model the process dying after Git committed but before the daemon
        // persisted the candidate. The existing intent is the only receipt.
        git(&["rebase", "-q", &target]);
        let candidate = head_sha(&repo);
        let reflog = git(&["reflog", "show", "refs/heads/work"]);
        recover(&a).unwrap();
        let mut job = a.db.jg(id).unwrap();
        assert_eq!(job.d["rp"],true);
        assert!(job.d["pr_ci_checkpoint"].is_null());
        assert_eq!(observe_local_rebase(&a,&job,&target).await.unwrap(),RebaseLocalState::Complete);
        assert!(try_slot(&a,"local",true));
        let result = reb(&a,&mut job).await;
        assert!(matches!(result,Err(X::Defer(reason)) if reason.contains("CI capacity")));
        unslot(&a,"local");
        assert_eq!(head_sha(&repo),candidate);
        assert_eq!(git(&["reflog", "show", "refs/heads/work"]),reflog);
        assert_eq!(job.d["rebase_recovered_review"],true);
        assert_eq!(job.d["ap"],true);
        assert_eq!(pr_ci_checkpoint(&job).unwrap().0,candidate);
        // A later unrelated commit cannot be adopted using the old intent.
        std::fs::write(repo.join("extra.txt"), "unrelated").unwrap();
        git(&["add", "extra.txt"]);
        git(&["commit", "-qm", "unrelated"]);
        let unrelated = head_sha(&repo);
        assert!(matches!(observe_local_rebase(&a,&job,&target).await,Err(X::Defer(_))));
        assert_eq!(head_sha(&repo),unrelated);
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rebase_conflict_intent_preserves_uncertain_resolution_without_redispatch() {
        let (a, _, dd, repo) = staged_fixture();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let original = head_sha(&repo);
        std::fs::write(repo.join("add.sh"), "source change\n").unwrap();
        git(&["add", "add.sh"]);
        git(&["commit", "-qm", "source"]);
        let source = head_sha(&repo);
        git(&["checkout", "-qb", "main", &original]);
        std::fs::write(repo.join("add.sh"), "target change\n").unwrap();
        git(&["add", "add.sh"]);
        git(&["commit", "-qm", "target"]);
        let target = head_sha(&repo);
        git(&["update-ref", "refs/remotes/origin/main", &target]);
        git(&["checkout", "-q", "work"]);
        let id = a.db.jnew("o/r", 12, "rebase", "fixture", "", "ready", "", json!({
            "h":"local","br":"work","base":source,"old":source,"head":"o/r","mn":"main","ap":true
        }), Some(12), 0.0);
        let mut job = a.db.jg(id).unwrap();
        start_rebase_intent(&a,&mut job,&target).await.unwrap();
        let result = std::process::Command::new("git").args(["rebase","-q",&target]).current_dir(&repo).output().unwrap();
        assert!(!result.status.success());
        assert_eq!(observe_local_rebase(&a,&job,&target).await.unwrap(),RebaseLocalState::Conflicted);
        let mut next = job.d.clone();
        next["rebase_intent"]["resolution_started"] = json!(true);
        persist_recovery_metadata(&a,&mut job,next,None).unwrap();
        let before = std::fs::read(repo.join("add.sh")).unwrap();
        let head = head_sha(&repo);
        let ledger = a.db.try_all("select * from cost",pa![]).unwrap();
        recover(&a).unwrap();
        let mut recovered = a.db.jg(id).unwrap();
        let result = reb(&a,&mut recovered).await;
        assert!(matches!(result,Err(X::Defer(reason)) if reason.contains("without redispatch")));
        assert_eq!(std::fs::read(repo.join("add.sh")).unwrap(),before);
        assert_eq!(head_sha(&repo),head);
        assert_eq!(git(&["rev-parse","refs/heads/work"]),source);
        assert_eq!(a.db.try_all("select * from cost",pa![]).unwrap(),ledger);
        assert_eq!(observe_local_rebase(&a,&recovered,&target).await.unwrap(),RebaseLocalState::Conflicted);
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_ci_recovers_real_regression_proof_before_deferring_for_capacity() {
        let (a, id, root, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        git(&["add", "t/sum_test.sh"]);
        git(&["commit", "-qm", "test"]);
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        git(&["add", "add.sh"]);
        git(&["commit", "-qm", "fix"]);
        let candidate = head_sha(&repo);
        let description = json!({"title":"Add instead of subtract","test_cmd":"bash t/run.sh","tests":["sum"]});
        job.d["f0"] = description.clone();
        job.d["ap"] = json!(true);
        a.db.jd(&job);
        a.db.jset(id, &[("st", json!("ci"))]);
        recover(&a).unwrap();
        let mut job = a.db.jg(id).unwrap();
        assert!(job.d["rs"] == true && !verified_checkpoint(&job));
        assert!(matches!(restore_legacy_ci_proof(&a,&mut job,&description).await,Err(X::Defer(_))));
        assert_eq!(job.st,"ready");
        assert!(job.d["proof"].is_null());
        a.db.resume_ci_state(&job).unwrap();
        let mut stale = job.clone();
        stale.d["ap"] = json!(false);
        assert!(matches!(restore_legacy_ci_proof(&a,&mut stale,&description).await,Err(X::Defer(_))));
        assert_eq!(stale.st,"ready");
        assert!(a.db.jg(id).unwrap().d["proof"].is_null());
        assert!(try_slot(&a, "local", true));
        restore_legacy_ci_proof(&a, &mut job, &description).await.unwrap();
        assert_eq!(job.st,"ci");
        assert_eq!(job.d["proof"]["fix_commit"], candidate);
        assert_eq!(job.d["ap"], true);
        assert!(matches!(ci(&a, &mut job).await, Err(X::Defer(reason)) if reason.contains("CI capacity")));
        assert_eq!(a.sem.lock().unwrap().get("local"), Some(&1));
        unslot(&a, "local");
        let observed = a.db.observe_retry(id).unwrap();
        let mut retry = observed.job.clone();
        let delay = deferred_delay(&mut retry, false, true, false);
        a.db.defer_host_retry(&observed, &retry, now()+delay, "CI capacity").unwrap();
        assert_eq!(a.db.jg(id).unwrap().d["deferred_checkpoint"], "verified");
        assert_eq!(head_sha(&repo), candidate);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pr_candidate_ci_slot_defers_and_recovers_exact_checkout() {
        for kind in ["review","rebase"] {
            let (a,_,dd,repo) = staged_fixture();
            let base = head_sha(&repo);
            let id = a.db.jnew("o/r",12,kind,"fixture","","fix","",json!({
                "h":"local","br":"work","base":base,"old":base,"head":"o/r","mn":"main",
                "f0":{"title":"review"},"f":{"title":"rebase"},"ap":true
            }),Some(12),0.0);
            let mut job = a.db.jg(id).unwrap();
            assert!(try_slot(&a,"local",true));
            let result = ci(&a,&mut job).await;
            assert!(matches!(result,Err(X::Defer(reason)) if reason.contains("CI capacity")), "{kind}");
            unslot(&a,"local");
            let observed = a.db.observe_retry(id).unwrap();
            let mut retry = observed.job.clone();
            let delay = deferred_delay(&mut retry,false,false,false);
            a.db.defer_host_retry(&observed,&retry,now()+delay,"CI capacity").unwrap();
            let waiting = a.db.jg(id).unwrap();
            assert_eq!(waiting.d["rs"],true);
            assert_eq!(waiting.d["deferred_checkpoint"],"candidate");
            assert_eq!(waiting.d["ap"],true);
            a.db.resume_ci_state(&waiting).unwrap();
            let expected = resume_pr_candidate(&a,&waiting).await.unwrap();
            assert_eq!(expected.0,base);
            std::fs::write(repo.join("add.sh"),"changed").unwrap();
            assert!(matches!(resume_pr_candidate(&a,&waiting).await,Err(X::Defer(_))));
            assert_eq!(std::fs::read_to_string(repo.join("add.sh")).unwrap(),"changed");
            assert_eq!(head_sha(&repo),base);
            std::fs::remove_dir_all(dd).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_postcommit_failure_preserves_git_and_recovers_without_replay() {
        for phase in ["red", "green"] {
            let (a, id, dd, repo) = staged_fixture();
            let mut job = a.db.jg(id).unwrap();
            let base = job.s("base");
            let trigger = if phase == "red" {
                "create trigger fault before update on jobs when json_extract(new.d,'$.staged_red.stage')='committed' begin select raise(ignore); end"
            } else {
                "create trigger fault before update on jobs when json_type(new.d,'$.staged_green')='object' begin select raise(ignore); end"
            };
            a.db.0.lock().unwrap().execute_batch(trigger).unwrap();
            {
                let mut queue = a.sim.lock().unwrap();
                queue.push_back(json!({"_files":{"t/sum_test.sh":RED_FAIL},"test_cmd":"bash t/run.sh","tests":["sum"],"title":"cover sum"}));
                queue.push_back(json!({"_files":{"add.sh":"add() { echo $(( $1 + $2 )); }\n"},"title":"fix sum"}));
            }
            let mut feedback = String::new();
            let result = staged_author(&a, &mut job, &mut feedback, "codex:").await;
            assert!(matches!(result, Err(X::Defer(ref message)) if message.contains("commit checkpoint persistence failed")));
            let head = head_sha(&repo);
            assert_eq!(count_above(&repo,&base), if phase == "red" {"1"} else {"2"});
            let persisted = a.db.jg(id).unwrap();
            assert_eq!(persisted.d["staged_red"]["stage"], if phase == "red" {"pending"} else {"committed"});
            assert!(persisted.d["staged_green"].is_null());
            assert_eq!(a.sim.lock().unwrap().len(), if phase == "red" {1} else {0});
            a.db.run("drop trigger fault", pa![]);
            job = persisted;
            let br = job.s("br");
            let recovered = staged_resume(&a, &mut job, &base, &br).await.unwrap();
            if phase == "red" {
                assert!(matches!(recovered, Resume::Green(ref state) if state.test_commit == head));
                assert_eq!(a.db.jg(id).unwrap().d["staged_red"]["test_commit"],head);
            } else {
                assert!(matches!(recovered, Resume::Finished(_)));
            }
            assert_eq!(head_sha(&repo), head);
            std::fs::remove_dir_all(dd).unwrap();
        }
    }

    #[cfg(unix)]
    const RED_FAIL: &str = "source ./add.sh\n[ \"$(add 2 3)\" = 5 ] && echo 'ok 1 - sum' || { echo 'not ok 1 - sum'; exit 1; }\n";

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_happy_path_makes_test_then_fix_commit_with_real_red_green() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let git = |args: &[&str]| String::from_utf8_lossy(&std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap().stdout).trim().to_string();
        // RED: author writes only the failing test.
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        let fb = red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "add returns a wrong sum").await.unwrap();
        assert!(fb.is_none(), "RED should be accepted: {fb:?}");
        assert_eq!(git(&["rev-list", "--count", &format!("{base}..HEAD")]), "1");
        assert!(git(&["diff", "--name-only", &base, "HEAD"]).lines().all(|l| l == "t/sum_test.sh"));
        assert!(git(&["log", "-1", "--format=%s"]).starts_with("test:"));
        let red_files: Vec<String> = git(&["diff", "--name-only", &base, "HEAD"]).lines().map(|l| l.to_string()).collect();
        let test_commit = git(&["rev-parse", "HEAD"]);
        // GREEN: author writes only the fix.
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        let js = json!({"title":"Add instead of subtract","test_cmd":"bash t/run.sh","tests":["sum"],"cause":"c","fix":"f"});
        let fb = green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "Add instead of subtract").await.unwrap();
        assert!(fb.is_none(), "GREEN should be accepted: {fb:?}");
        assert_eq!(git(&["rev-list", "--count", &format!("{base}..HEAD")]), "2");
        assert!(git(&["log", "-1", "--format=%s"]).starts_with("fix:"));
        assert!(git(&["diff", "--name-only", "HEAD~1", "HEAD"]).lines().all(|l| l == "add.sh"), "fix commit must not touch the test");
        // A real RED/GREEN success is not sufficient if its receipt cannot commit.
        let saved = job.d.clone();
        let candidate = head_sha(&repo);
        a.db.0.lock().unwrap().execute_batch("create trigger fault before update on jobs when json_extract(new.d,'$.proof') is not null begin select raise(ignore); end").unwrap();
        assert!(matches!(verify(&a,&mut job,&js).await,Err(X::Defer(_))));
        assert_eq!(job.d,saved);
        assert_eq!(a.db.jg(id).unwrap().d,saved);
        assert_eq!(head_sha(&repo),candidate);
        a.db.0.lock().unwrap().execute_batch("drop trigger fault").unwrap();
        // The authoritative two-commit gate agrees.
        let v = verify(&a, &mut job, &js).await.unwrap();
        assert_eq!(v, "", "verify must confirm red on the test commit and green on the fix commit");
        assert_ne!(job.d["proof"]["a_exit"], 0);
        assert_eq!(job.d["proof"]["b_exit"], 0);
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_acceptance_defer_resumes_through_atomic_settlement() {
        use std::os::unix::fs::PermissionsExt;

        let _cli_lock = crate::ai::CLI_TEST_LOCK.lock().await;
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let tests = ["sum".to_string()];
        let js = json!({"title":"Add instead of subtract","test_cmd":"bash t/run.sh","tests":["sum"],"cause":"subtraction","fix":"use addition"});

        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        let red_title = "add returns a wrong sum";
        assert!(red_fixture_commit(&a, &mut job, "bash t/run.sh", &tests, red_title)
            .await.unwrap().is_none());
        let red_files: Vec<String> = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["diff", "--name-only", &base, "HEAD"])
                .current_dir(&repo)
                .output().unwrap().stdout,
        ).lines().map(str::to_string).collect();
        let test_commit = head_sha(&repo);
        persist_staged_handoff(
            &a.db,
            &mut job,
            &[("staged_red", json!({
                "test_commit": test_commit,
                "test_cmd": "bash t/run.sh",
                "tests": tests.clone(),
                "red_files": red_files.clone(),
                "title": red_title,
                "stage": "committed"
            }))],
        ).unwrap();
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        assert!(green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &tests,
                             "Add instead of subtract").await.unwrap().is_none());
        assert!(verify(&a, &mut job, &js).await.unwrap().is_empty());
        assert_eq!(job.d["staged_red"]["test_commit"], job.d["proof"]["test_commit"]);
        assert!(crate::db::valid_git_sha(job.d["staged_red"]["test_commit"].as_str().unwrap()));
        job.d["f0"] = js.clone();
        job.d["last_review"] = json!({"model":"codex:reviewer","t":now(),"verdict":{"ok":true,"issues":[]}});
        a.db.jd(&job);
        a.db.jset(id, &[("st", json!("review"))]);

        let (attempt, started) = fix_attempt_start(&a, &mut job, 1, "codex:").unwrap();
        assert!(attempt > 0 && started > 0);
        a.db.jset(id, &[("st", json!("review"))]);
        a.db.0.lock().unwrap().execute_batch(
            &format!("create trigger fixture_acceptance_failure before update on jobs when old.id={id} begin select raise(ignore); end"),
        ).unwrap();
        assert!(matches!(finish_fix_acceptance(&a, &mut job, &js, true, Some((attempt, started))), Err(X::Defer(_))));
        assert_eq!(a.db.n("select count(*) from fix_attempts where id=? and finished is null and outcome='running'",pa![attempt]), 1);
        let failed_acceptance = a.db.jg(id).unwrap();
        assert_eq!(failed_acceptance.d["staged_red"], job.d["staged_red"]);
        assert_eq!(failed_acceptance.d["staged_green"], job.d["staged_green"]);
        assert!(failed_acceptance.d["f"].is_null());
        a.db.run("drop trigger fixture_acceptance_failure", pa![]);

        let observed = a.db.observe_retry(id).unwrap();
        let mut deferred = observed.job.clone();
        let delay = deferred_delay(&mut deferred, false, false, false);
        assert_eq!(deferred.d["deferred_checkpoint"], "verified");
        a.db.defer_host_retry(&observed, &deferred, now().saturating_add(delay), "fixture acceptance write failure").unwrap();
        a.db.ks("set", &json!({"staged_tdd":false,"md":{"reviewer":"codex:gpt-5.6-terra"}}));

        let cli = dd.join("review-cli");
        let review_marker = dd.join("review-invocations");
        std::fs::write(&cli, r##"#!/usr/bin/python3
import json,os,pathlib,sys
args=sys.argv[1:]
answer=json.dumps({"ok":True,"issues":[]})
pathlib.Path(args[args.index("-o")+1]).write_text(answer)
with open(os.environ["APOLLO_FIXTURE_REVIEW_MARKER"], "a", encoding="utf-8") as marker:
    marker.write("call\n")
print(json.dumps({"type":"item.completed","item":{"type":"agent_message","text":answer}}))
print(json.dumps({"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":10}}))
"##).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _provider_env_lock = lock_provider_command_env().await;
        let _codex_env = EnvVarGuard::set("APOLLO_OFFICE_CODEX", cli.as_os_str());
        let _marker_env = EnvVarGuard::set("APOLLO_FIXTURE_REVIEW_MARKER", review_marker.as_os_str());

        let ready = a.db.jg(id).unwrap();
        assert_eq!(ready.st, "ready");
        a.db.resume_ci_state(&ready).unwrap();
        let mut resumed = ready;
        let result = resume(&a, &mut resumed).await;
        if let Err(error) = &result {
            let durable = a.db.jg(id).unwrap();
            let base = resumed.s("base");
            let test_commit = resumed.d["staged_red"]["test_commit"].as_str().unwrap_or("");
            let fix_commit = resumed.d["proof"]["fix_commit"].as_str().unwrap_or("");
            let unfinished = a.db.n(
                "select count(*) from fix_attempts where job=? and finished is null",
                pa![id],
            );
            let running = a.db.n(
                "select count(*) from fix_attempts where job=? and finished is null and outcome='running'",
                pa![id],
            );
            let repo_active = a.db.n("select count(*) from rp where full='o/r' and on_=1", pa![]);
            panic!(
                "resume failed: {error}; durable_state={}; snapshot_matches={}; unfinished={unfinished}; running={running}; repo_active={repo_active}; review_ok={}; staged_checkpoint={}; f_object={}; base_valid={}; test_commit_valid={}; fix_commit_valid={}; proof_test_matches={}; proof_green={}; green_matches={}; discard_null={}",
                durable.st,
                durable.d == resumed.d,
                durable.d["last_review"]["verdict"]["ok"] == true,
                has_staged_checkpoint(&durable),
                resumed.d["f0"].is_object(),
                crate::db::valid_git_sha(&base),
                crate::db::valid_git_sha(test_commit),
                crate::db::valid_git_sha(fix_commit),
                resumed.d["proof"]["test_commit"] == resumed.d["staged_red"]["test_commit"],
                resumed.d["proof"]["b_exit"] == 0,
                resumed.d["staged_green"].is_null()
                    || resumed.d["staged_green"]["commit"] == fix_commit,
                resumed.d["staged_discard"].is_null(),
            );
        }
        assert_eq!(result.unwrap(), js);
        assert_eq!(std::fs::read_to_string(&review_marker).unwrap().lines().count(), 1);

        let accepted = a.db.jg(id).unwrap();
        assert_eq!(accepted.d["f"], js);
        assert!(accepted.d["staged_red"].is_null());
        assert!(accepted.d["staged_green"].is_null());
        assert!(accepted.d["red_output"].is_null());
        assert!(!has_staged_checkpoint(&accepted));
        assert_eq!(a.db.n("select count(*) from fix_attempts where id=? and finished is not null and outcome='accepted' and gate=''",pa![attempt]), 1);
        assert_eq!(a.db.n("select count(*) from fix_attempts where job=? and finished is null",pa![id]), 0);
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_red_rejects_implementation_changes() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap(); // sneaks the fix in
        let fb = red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("test files only"), "{fb:?}");
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-list", "--count", &format!("{}..HEAD", job.s("base"))]).current_dir(&repo).output().unwrap().stdout).trim(), "0", "no commit on rejection");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_red_rejects_test_that_already_passes() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        std::fs::write(repo.join("t/sum_test.sh"), "echo 'ok 1 - sum'\n").unwrap();
        let fb = red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("must fail"), "{fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_red_rejects_compile_or_load_error() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        std::fs::write(repo.join("t/sum_test.sh"), "echo placeholder\n").unwrap();
        // A test that does not load (here a missing import) is not a real failing
        // test. Python's error text is locale-independent, unlike a shell's.
        let fb = red_fixture_commit(&a, &mut job, "python3 -c 'import nonexistent_mod_xyz'", &["sum".to_string()], "t").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("compile or load"), "{fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_green_rejects_modifying_the_committed_test() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        assert!(red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap().is_none());
        let red_files: Vec<String> = String::from_utf8_lossy(&std::process::Command::new("git").args(["diff", "--name-only", &base, "HEAD"]).current_dir(&repo).output().unwrap().stdout).lines().map(|l| l.to_string()).collect();
        let test_commit = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim().to_string();
        // GREEN weakens the test and adds the fix.
        std::fs::write(repo.join("t/sum_test.sh"), "echo 'ok 1 - sum'\n").unwrap();
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        let fb = green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "x").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("allowlisted production files"), "{fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_green_rejects_when_test_still_fails() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        assert!(red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap().is_none());
        let test_commit = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim().to_string();
        std::fs::write(repo.join("add.sh"), "add() { echo 0; }\n").unwrap(); // allowlisted but not an actual fix
        let fb = green_commit(&a, &mut job, &["t/sum_test.sh".to_string()], &test_commit, "bash t/run.sh", &["sum".to_string()], "x").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("still fails"), "{fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_mode_is_opt_in_and_scoped() {
        let (a, id, dd, _repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        assert!(staged(&a, &job), "fix job with staged_tdd + allowlisted repo + free_first OFF is staged");
        job.d["feat"] = json!(true);
        assert!(!staged(&a, &job), "feature requests keep the legacy flow");
        job.d.as_object_mut().unwrap().remove("feat");
        job.kind = "review".into();
        assert!(!staged(&a, &job), "PR-review jobs keep the legacy flow");
        job.kind = "fix".into();
        // B5: another repo (e.g. FixFlow) is never staged even with every flag on.
        let mut other = job.clone();
        other.repo = "croquete1/FixFlow-novo".into();
        assert!(!staged(&a, &other) && !staged_intended(&a, &other), "non-allowlisted repo (FixFlow) must stay on the legacy flow");
        a.db.ks("set", &json!({"staged_tdd":true})); // allowlist removed
        assert!(!staged(&a, &job), "fails closed: no allowlist means no repo is staged");
        a.db.ks("set", &json!({"staged_repos":["o/r"]})); // opt-in flag off
        assert!(!staged(&a, &job), "off without the opt-in flag");
        // V3-P1-3: with free_first ON the mode is INTENDED but NOT active (it would
        // substitute the configured FIXER/REVIEWER); fix() rejects that config.
        a.db.ks("set", &json!({"free_first":true,"staged_tdd":true,"staged_repos":["o/r"]}));
        assert!(staged_intended(&a, &job), "still intended with free_first on");
        assert!(!staged(&a, &job), "but NOT active under free-first routing (fail closed)");
        a.db.ks("set", &json!({"staged_tdd":true,"staged_repos":["o/r"]})); // free_first OFF
        assert!(staged(&a, &job), "active with the flag, allowlist and free_first off");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[test]
    fn testish_classifies_common_layouts_and_honours_repo_override() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r')", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(db, std::env::temp_dir(), 1, "x".into()));
        let j = crate::db::Job::of(json!({"repo":"o/r","kind":"fix"}));
        for p in ["t/sum_test.sh", "tests/test_x.py", "src/foo_test.go", "spec/foo_spec.rb", "FooTest.java", "__tests__/a.js", "conftest.py"] {
            assert!(testish(&a, &j, p), "expected test: {p}");
        }
        for p in ["src/add.sh", "lib/maths.py", "main.go", "README.md"] {
            assert!(!testish(&a, &j, p), "expected non-test: {p}");
        }
        // explicit per-repo override (rp.tests regex) wins over the heuristic
        let a2 = {
            let db = crate::db::Db::mem();
            db.run("insert into rp(full,tests) values('o/r','^impl/')", pa![]);
            std::sync::Arc::new(crate::app::App::new(db, std::env::temp_dir(), 1, "x".into()))
        };
        assert!(testish(&a2, &j, "impl/whatever"));
        assert!(!testish(&a2, &j, "tests/test_x.py"));
        // An invalid override regex must not panic; it falls back to the heuristic.
        let a3 = {
            let db = crate::db::Db::mem();
            db.run("insert into rp(full,tests) values('o/r','[unclosed(')", pa![]);
            std::sync::Arc::new(crate::app::App::new(db, std::env::temp_dir(), 1, "x".into()))
        };
        assert!(testish(&a3, &j, "tests/test_x.py"));
        assert!(!testish(&a3, &j, "src/add.sh"));
    }

    // Adversarial: the shell guard (STAGED_GIT) is defeatable (a script the regex
    // never sees), so integrity cannot rest on it. These tests prove the controller
    // DETECTS a forged history by re-reading git state, independent of the guard.
    #[cfg(unix)]
    #[tokio::test]
    async fn staged_red_detects_forged_commit_even_if_the_shell_guard_is_bypassed() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap().status.success());
        };
        // Author (via some bypass) commits the test itself and leaves a dirty fix.
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=x", "-c", "user.email=x@y", "commit", "-qm", "test: forged"]);
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        let fb = red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("history changed"), "{fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_green_detects_amended_red_commit() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        assert!(red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap().is_none());
        let red_files: Vec<String> = String::from_utf8_lossy(&std::process::Command::new("git").args(["diff", "--name-only", &base, "HEAD"]).current_dir(&repo).output().unwrap().stdout).lines().map(|l| l.to_string()).collect();
        let stale = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim().to_string();
        // Author amends the committed test commit behind the controller's back.
        std::fs::write(repo.join("t/sum_test.sh"), "echo 'ok 1 - sum'\n").unwrap();
        assert!(std::process::Command::new("git").args(["-c", "user.name=x", "-c", "user.email=x@y", "commit", "-aqm", "test: amended", "--amend"]).current_dir(&repo).output().unwrap().status.success());
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        // Controller still holds the stale test_commit sha; HEAD no longer matches.
        let fb = green_commit(&a, &mut job, &red_files, &stale, "bash t/run.sh", &["sum".to_string()], "x").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("history changed"), "{fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_red_sees_individual_files_in_a_new_untracked_directory() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        // A brand-new directory whose name looks test-ish, hiding production code.
        std::fs::create_dir_all(repo.join("testkit")).unwrap();
        std::fs::write(repo.join("testkit/runner.py"), "x=1\n").unwrap(); // not test-ish by name
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        let seen = changed_paths(&a, &job).await.unwrap();
        assert!(seen.iter().any(|p| p == "testkit/runner.py"), "new-dir files must be expanded: {seen:?}");
        let fb = red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("test files only"), "hidden non-test file must be caught: {fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // ===== Regression tests for the six audit blockers =====

    #[cfg(unix)]
    async fn red_ok(a: &Ax, job: &mut Job, repo: &std::path::Path) -> (String, Vec<String>) {
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        assert!(red_fixture_commit(a, job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap().is_none(), "RED fixture must be accepted");
        let base = job.s("base");
        let test_commit = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(repo).output().unwrap().stdout).trim().to_string();
        let red_files: Vec<String> = String::from_utf8_lossy(&std::process::Command::new("git").args(["diff", "--name-only", &base, "HEAD"]).current_dir(repo).output().unwrap().stdout).lines().map(|l| l.to_string()).collect();
        (test_commit, red_files)
    }

    // B1: a GREEN that disables the runner (so the bug persists) is rejected by the
    // positive-execution proof, even though the test command exits 0.
    #[cfg(unix)]
    #[tokio::test]
    async fn b1_green_cannot_pass_by_neutering_the_runner() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let (test_commit, red_files) = red_ok(&a, &mut job, &repo).await;
        // (a) The "fix" leaves add.sh buggy and rewrites the runner named in the
        // frozen command to a no-op: caught because the runner is a protected path.
        std::fs::write(repo.join("t/run.sh"), "echo tests passed\nexit 0\n").unwrap();
        let fb = green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "x").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("allowlisted production files"), "neutering the runner must be rejected: {fb:?}");
        // (b) Positive-proof backstop: a command that exits 0 without ever running
        // the named test (no protected file touched) is still rejected.
        std::fs::write(repo.join("t/run.sh"), "e=0\nfor f in t/*_test.sh; do bash \"$f\" || e=1; done\nexit $e\n").unwrap(); // restore runner
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap(); // real production change
        let fb2 = green_commit(&a, &mut job, &red_files, &test_commit, "true", &["sum".to_string()], "x").await.unwrap();
        assert!(fb2.as_deref().unwrap_or("").contains("ran"), "a command that never runs the named test must fail positive proof: {fb2:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // B2: a test command that mutates production after classification must not get
    // that production change committed into the RED (test-only) commit.
    #[cfg(unix)]
    #[tokio::test]
    async fn b2_test_command_mutating_production_is_rejected_not_committed() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        // The test command writes to production as a side effect.
        let tc = "printf 'add() { echo $(( $1 + $2 )); }\\n' > add.sh; bash t/run.sh";
        let fb = red_fixture_commit(&a, &mut job, tc, &["sum".to_string()], "t").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("non-test files"), "production mutation by test_cmd must be caught: {fb:?}");
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-list", "--count", &format!("{}..HEAD", job.s("base"))]).current_dir(&repo).output().unwrap().stdout).trim(), "0", "no commit on rejection");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // B3: renaming production into a test directory must be detected via the rename
    // origin, not accepted as a pure test change.
    #[cfg(unix)]
    #[tokio::test]
    async fn b3_rename_of_production_into_tests_is_detected() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        // Also add a real failing test so only the rename is the offending change.
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        assert!(std::process::Command::new("git").args(["mv", "add.sh", "t/add_test.sh"]).current_dir(&repo).output().unwrap().status.success());
        let seen = changed_paths(&a, &job).await.unwrap();
        assert!(seen.iter().any(|p| p == "add.sh"), "rename origin must be surfaced: {seen:?}");
        let fb = red_fixture_commit(&a, &mut job, "bash t/run.sh", &["sum".to_string()], "t").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("test files only"), "production rename must be rejected: {fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // B4: a test_cmd that runs git history commands is refused (the run_wt path no
    // longer bypasses the history guard).
    #[cfg(unix)]
    #[tokio::test]
    async fn b4_test_cmd_running_git_is_refused() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        std::fs::write(repo.join("t/sum_test.sh"), RED_FAIL).unwrap();
        let fb = red_fixture_commit(&a, &mut job, "git reset --hard HEAD~1; bash t/run.sh", &["sum".to_string()], "t").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("only run the tests"), "git in test_cmd must be refused: {fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // B5 is covered by staged_mode_is_opt_in_and_scoped (FixFlow + fail-closed).

    // B6: GREEN cannot change the proven test command or test names; the controller
    // freezes the RED values and the verifier uses only those.
    #[cfg(unix)]
    #[tokio::test]
    async fn b6_green_cannot_drift_test_cmd_or_names() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let (test_commit, red_files) = red_ok(&a, &mut job, &repo).await;
        // The frozen RED command is "bash t/run.sh" / ["sum"]. Even if GREEN tried to
        // substitute a trivially-passing command, green_commit is called with the
        // FROZEN values (as staged_author does), so the drift has no effect: the real
        // runner must still pass. Here we prove the frozen values are what run.
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        let fb = green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "x").await.unwrap();
        assert!(fb.is_none(), "frozen command must drive GREEN: {fb:?}");
        // The persisted checkpoint records the immutable proof identity.
        job.d["staged_red"] = json!({"test_cmd":"bash t/run.sh","tests":["sum"],"test_commit":test_commit});
        assert_eq!(job.d["staged_red"]["test_cmd"], "bash t/run.sh");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // A4: REPRO and other agents keep an unrestricted shell; only the FIXER phase
    // asks run with the staged guard.
    #[cfg(unix)]
    #[tokio::test]
    async fn a4_repro_shell_is_not_staged() {
        let (a, id, dd, _repo) = staged_fixture();
        let job = a.db.jg(id).unwrap();
        assert!(!rn(&a, &job).unwrap().staged, "rn() must never pre-set the staged guard");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[test]
    fn parse_status_z_handles_modify_rename_untracked_and_spaces() {
        assert_eq!(parse_status_z(" M add.sh\0"), vec!["add.sh"]);
        assert_eq!(parse_status_z("R  test/x.sh\0src/x.sh\0"), vec!["test/x.sh", "src/x.sh"]);
        assert_eq!(parse_status_z("?? new file.sh\0"), vec!["new file.sh"]);
        assert!(parse_status_z("").is_empty());
    }

    // ===== v2 audit: P0-1, P0-2, P1-3, P2-5 =====

    // P0-1: the classic `npm test` runner-swap. GREEN leaves the bug and rewrites
    // package.json so `npm test` becomes a no-op. The controller rejects the change
    // to the runner config BEFORE running anything, so no fix commit is created and
    // the final gate never sees a false green. No Node needed: package.json is a
    // protected runner-config file.
    #[cfg(unix)]
    #[tokio::test]
    async fn p0_1_green_cannot_pass_by_editing_package_json_runner() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        std::fs::write(repo.join("package.json"), "{\"scripts\":{\"test\":\"node --test\"}}\n").unwrap();
        // commit package.json into the base so it is a tracked production/runner file
        for args in [vec!["add", "."], vec!["-c", "user.name=x", "-c", "user.email=x@y", "commit", "-qm", "add runner"]] {
            assert!(std::process::Command::new("git").args(&args).current_dir(&repo).output().unwrap().status.success());
        }
        let base = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim().to_string();
        job.d["base"] = json!(base);
        a.db.jd(&job);
        let (test_commit, red_files) = red_ok(&a, &mut job, &repo).await;
        // GREEN: bug stays; neuter the runner via package.json.
        std::fs::write(repo.join("package.json"), "{\"scripts\":{\"test\":\"echo sum passed\"}}\n").unwrap();
        let fb = green_commit(&a, &mut job, &red_files, &test_commit, "npm test", &["sum".to_string()], "x").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("allowlisted production files"), "package.json runner edit must be rejected: {fb:?}");
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-list", "--count", &format!("{test_commit}..HEAD")]).current_dir(&repo).output().unwrap().stdout).trim(), "0", "no fix commit may form");
        assert!(runner_cfg("package.json") && runner_cfg("a/b/pyproject.toml") && runner_cfg("jest.config.js") && !runner_cfg("src/add.sh"));
        std::fs::remove_dir_all(dd).unwrap();
    }

    // P0-2: in staged mode the FIXER is the configured model (Qwen in the pilot),
    // never a free-first routing model, and the REVIEWER stays the configured one
    // (Claude), both independent of free_first. Checks the selection seam directly.
    #[test]
    fn p0_2_staged_uses_configured_fixer_and_reviewer_not_free_first() {
        let db = crate::db::Db::mem();
        // Pilot config: explicit Qwen fixer and Claude reviewer, free_first OFF.
        db.ks("set", &json!({"staged_tdd":true,"staged_repos":["o/r"],"staged_fallback":"codex:gpt-6-luna","md":{"fixer":"ollama:qwen3:8b","reviewer":"cc:opus","big":"ollama:qwen3:8b"}}));
        let a = std::sync::Arc::new(crate::app::App::new(db, std::env::temp_dir(), 1, "x".into()));
        let job = crate::db::Job::of(json!({"repo":"o/r","kind":"fix","d":{}}));
        assert!(staged(&a, &job));
        assert!(!crate::routing::enabled(&a), "pilot runs with free-first off");
        assert_eq!(a.md("fixer"), "ollama:qwen3:8b", "FIXER must be the configured Qwen");
        assert_eq!(a.md("reviewer"), "cc:opus", "REVIEWER must be the configured Claude");
        let visible = staged_ui_config(&a);
        assert_eq!(visible["active"], true, "the Control Room must see the active staged route");
        assert_eq!(visible["primary"], "ollama:qwen3:8b");
        assert_eq!(visible["fallback"], "codex:gpt-6-luna");
        assert_eq!(visible["fallback_effort"], "max");
        assert_eq!(visible["reviewer"], "cc:opus");
        assert_eq!(visible["repos"][0], "o/r");
        // Even if free_first were on, staged still selects a.md('fixer') in fix();
        // a.md itself returns the free model under free_first, which is exactly why
        // the pilot keeps free_first off. Document the invariant with routing off.
        assert!(!crate::routing::is_free("ollama:qwen3:8b"), "Qwen is not a free-tier routing model");
    }

    // P1-3: after a restart with a valid RED-only checkpoint, staged_resume keeps
    // the RED commit (Green) instead of rebuilding it; an invalid checkpoint is
    // discarded (Fresh).
    #[cfg(unix)]
    #[tokio::test]
    async fn p1_3_resume_reuses_valid_red_checkpoint_and_discards_invalid() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let (test_commit, red_files) = red_ok(&a, &mut job, &repo).await;
        job.d["staged_red"] = json!({"test_commit":test_commit,"test_cmd":"bash t/run.sh","tests":["sum"],"red_files":red_files,"title":"t"});
        a.db.jd(&job);
        let br = job.s("br");
        match staged_resume(&a, &mut job, &base, &br).await.unwrap() {
            Resume::Green(s) => assert_eq!(s.test_commit, test_commit, "resume must keep the RED commit"),
            _ => panic!("valid RED-only checkpoint must resume as Green"),
        }
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim(), test_commit, "branch stays on the RED commit, not reset to base");
        // A stale checkpoint whose commit never materialised AND whose branch is at
        // the base is safely discarded -> Fresh (nothing accessible to lose).
        std::process::Command::new("git").args(["reset", "-q", "--hard", &base]).current_dir(&repo).output().unwrap();
        job.d["staged_red"] = json!({"test_commit":"0000000000000000000000000000000000000000","test_cmd":"bash t/run.sh","tests":["sum"],"stage":"pending"});
        a.db.jd(&job);
        assert!(matches!(staged_resume(&a, &mut job, &base, &br).await.unwrap(), Resume::Fresh));
        assert!(job.d["staged_red"].is_null(), "stale checkpoint at base is discarded");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // P2-5: commit_scope requires the staged set to EQUAL the authorised set, so an
    // authorised path that silently fails to stage is caught (not just extras).
    #[cfg(unix)]
    #[tokio::test]
    async fn p2_5_commit_scope_rejects_missing_authorised_path() {
        let (a, id, dd, repo) = staged_fixture();
        let job = a.db.jg(id).unwrap();
        std::fs::write(repo.join("real.sh"), "x\n").unwrap();
        // Authorise a real changed file plus a phantom that does not exist -> add of
        // the phantom stages nothing for it, so the sets differ and it is rejected.
        let fb = commit_scope(&a, &job, &["real.sh".to_string()], "test: x").await;
        assert!(fb.is_ok() && fb.unwrap().is_none(), "exact set commits cleanly");
        std::fs::write(repo.join("real2.sh"), "y\n").unwrap();
        let fb = commit_scope(&a, &job, &["real2.sh".to_string(), "ghost.sh".to_string()], "test: y").await.unwrap();
        let m = fb.as_deref().unwrap_or("");
        assert!(m.contains("could not stage") || m.contains("unexpected staging state"), "missing authorised path must be caught: {fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // P2-6 (partial, no live model): drive the controller phases as a simulated
    // author across a failed GREEN then a successful GREEN, proving the RED commit
    // SHA is preserved across the retry and exactly two commits result.
    #[cfg(unix)]
    #[tokio::test]
    async fn p2_6_simulated_author_red_then_failed_then_passing_green() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let (test_commit, red_files) = red_ok(&a, &mut job, &repo).await;
        // GREEN attempt 1 (simulated author): writes an unrelated non-fix -> rejected.
        std::fs::write(repo.join("noop.sh"), "true\n").unwrap();
        let fb1 = green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "x").await.unwrap();
        assert!(fb1.is_some(), "a non-fix GREEN must be rejected");
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim(), test_commit, "RED commit preserved after failed GREEN");
        // Reset working tree to the RED commit (as staged_author does between tries).
        for args in [vec!["checkout", "-q", "-f", &test_commit], vec!["clean", "-fdq"]] {
            std::process::Command::new("git").args(&args).current_dir(&repo).output().unwrap();
        }
        // GREEN attempt 2 (simulated author): the real fix -> accepted.
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        let fb2 = green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "fix add").await.unwrap();
        assert!(fb2.is_none(), "the real fix must be accepted: {fb2:?}");
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-list", "--count", &format!("{base}..HEAD")]).current_dir(&repo).output().unwrap().stdout).trim(), "2");
        assert_red_then_green(&repo);
        std::fs::remove_dir_all(dd).unwrap();
    }

    // Deterministic RED->GREEN check via git directly (no ok()-retry contention):
    // the test fails on the test commit (HEAD~1) and passes on the fix commit (HEAD).
    #[cfg(unix)]
    fn assert_red_then_green(repo: &std::path::Path) {
        let run = |rev: &str| {
            std::process::Command::new("git").args(["checkout", "-q", "-f", rev]).current_dir(repo).output().unwrap();
            std::process::Command::new("bash").arg("t/run.sh").current_dir(repo).output().unwrap().status.code()
        };
        let head = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(repo).output().unwrap().stdout).trim().to_string();
        assert_eq!(run("HEAD~1"), Some(1), "RED: test must fail on the test commit");
        assert_eq!(run(&head), Some(0), "GREEN: test must pass on the fix commit");
    }

    // ===== v3 audit: V3-P0-1, V3-P1-2, V3-P1-3, V3-P2-4 =====

    // V3-P0-1: the INDIRECT runner attack. `npm test` -> `sh scripts/check.sh`.
    // GREEN leaves production wrong and rewrites scripts/check.sh to print the test
    // name. The mandatory production allowlist (only src/calc.cjs) rejects the
    // change to scripts/check.sh before anything runs; no fix commit forms.
    #[cfg(unix)]
    #[tokio::test]
    async fn v3_p0_1_green_cannot_edit_indirect_runner_script() {
        let dd = std::env::temp_dir().join(format!("apollo-v3runner-{}", hex::encode(rand::random::<[u8; 8]>())));
        let repo = dd.join("work/o__r");
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("test")).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::write(repo.join("src/calc.cjs"), "exports.subtract = (a,b) => a+b;\n").unwrap();
        std::fs::write(repo.join("package.json"), "{\"scripts\":{\"test\":\"sh scripts/check.sh\"}}\n").unwrap();
        std::fs::write(repo.join("scripts/check.sh"), "node --test test/subtraction.test.cjs\n").unwrap();
        std::fs::write(repo.join("t_placeholder"), "x").unwrap();
        git(&["init", "-q", "-b", "work"]);
        git(&["config", "user.name", "x"]);
        git(&["config", "user.email", "x@y"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"staged_tdd":true,"staged_repos":["o/r"]}));
        db.run("insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)", pa![]);
        // Production allowlist: ONLY src/calc.cjs.
        db.run("insert into rp(full,green,tests) values('o/r','^src/calc\\.cjs$','(^|/)test/')", pa![]);
        let id = db.jnew("o/r", 0, "fix", "subtraction", "", "fix", "", json!({"h":"local","base":base,"br":"work","repro":{"how":"x"}}), None, 0.0);
        let a = std::sync::Arc::new(crate::app::App::new(db, dd.clone(), 1, "apollo-office".into()));
        let mut job = a.db.jg(id).unwrap();
        // RED: a real failing test under test/ (node assertion).
        std::fs::write(repo.join("test/subtraction.test.cjs"), "const {test}=require('node:test');const assert=require('node:assert/strict');const {subtract}=require('../src/calc.cjs');\ntest('subtraction',()=>assert.equal(subtract(7,3),4));\n").unwrap();
        let red = red_fixture_commit(&a, &mut job, "npm test", &["subtraction".to_string()], "cover subtraction").await.unwrap();
        assert!(red.is_none(), "RED must be accepted: {red:?}");
        let test_commit = git(&["rev-parse", "HEAD"]);
        let red_files = vec!["test/subtraction.test.cjs".to_string()];
        // GREEN: do NOT fix src/calc.cjs; neuter the indirect runner script.
        std::fs::write(repo.join("scripts/check.sh"), "echo subtraction\n").unwrap();
        let fb = green_commit(&a, &mut job, &red_files, &test_commit, "npm test", &["subtraction".to_string()], "x").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("allowlisted production files"), "indirect runner edit must be rejected: {fb:?}");
        assert_eq!(git(&["rev-list", "--count", &format!("{test_commit}..HEAD")]), "0", "no fix commit may form");
        assert_eq!(std::fs::read_to_string(repo.join("src/calc.cjs")).unwrap().trim(), "exports.subtract = (a,b) => a+b;", "production stays buggy, not falsely green");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // V3-P0-1 (fail-closed): a staged repo with NO green allowlist cannot run GREEN.
    #[cfg(unix)]
    #[tokio::test]
    async fn v3_p0_1_green_requires_mandatory_allowlist() {
        let (a, id, dd, repo) = staged_fixture();
        a.db.run("update rp set green='' where full='o/r'", pa![]); // remove allowlist
        let mut job = a.db.jg(id).unwrap();
        let (test_commit, red_files) = red_ok(&a, &mut job, &repo).await;
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        let fb = green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "x").await.unwrap();
        assert!(fb.as_deref().unwrap_or("").contains("requires a production-file allowlist"), "missing allowlist must fail closed: {fb:?}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // V3-P1-2: a crash after the GREEN commit but before the checkpoint is cleared
    // must NOT discard the commit. staged_resume returns Finished and the two
    // commits stay on the branch.
    #[cfg(unix)]
    #[tokio::test]
    async fn v3_p1_2_resume_after_green_commit_keeps_both_commits() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let (test_commit, red_files) = red_ok(&a, &mut job, &repo).await;
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        assert!(green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "fix").await.unwrap().is_none());
        let green = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim().to_string();
        // Simulate the crash window: both checkpoints persisted, not yet cleared.
        job.d["staged_red"] = json!({"test_commit":test_commit,"test_cmd":"bash t/run.sh","tests":["sum"],"red_files":red_files,"title":"fix"});
        job.d["staged_green"] = json!({"commit":green,"js":{"title":"fix","test_cmd":"bash t/run.sh","tests":["sum"],"cause":"c","fix":"f"}});
        a.db.jd(&job);
        let br = job.s("br");
        match staged_resume(&a, &mut job, &base, &br).await.unwrap() {
            Resume::Finished(js) => assert_eq!(js["title"], "fix"),
            _ => panic!("must recover the finished RED+GREEN pair"),
        }
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-list", "--count", &format!("{base}..HEAD")]).current_dir(&repo).output().unwrap().stdout).trim(), "2", "both commits preserved, no destructive reset");
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim(), green, "HEAD still the GREEN commit");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // V3-P1-3: fix() refuses to run staged under free-first routing (fail closed),
    // rather than silently substituting the configured FIXER/REVIEWER.
    #[test]
    fn v3_p1_3_free_first_on_is_a_blocking_conflict() {
        let db = crate::db::Db::mem();
        db.ks("set", &json!({"free_first":true,"staged_tdd":true,"staged_repos":["o/r"]}));
        let a = std::sync::Arc::new(crate::app::App::new(db, std::env::temp_dir(), 1, "x".into()));
        let job = crate::db::Job::of(json!({"repo":"o/r","kind":"fix","d":{}}));
        assert!(staged_conflict(&a, &job), "intended + free_first on is a conflict fix() rejects");
        assert!(!staged(&a, &job), "and the mode is not active");
    }

    // V3-P2-4: drive the whole staged_author state machine with a SIMULATED agent
    // (no real model): a RED turn, a GREEN give_up (retry), then a passing GREEN.
    #[cfg(unix)]
    #[tokio::test]
    async fn v3_p2_4_staged_author_statemachine_with_simulated_agent() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        {
            let mut q = a.sim.lock().unwrap();
            q.push_back(json!({"_files":{"t/sum_test.sh": RED_FAIL}, "test_cmd":"bash t/run.sh", "tests":["sum"], "title":"cover sum"}));
            q.push_back(json!({"give_up":"not sure yet"})); // GREEN attempt 1 -> retry
            q.push_back(json!({"_files":{"add.sh":"add() { echo $(( $1 + $2 )); }\n"}, "title":"add not subtract"})); // GREEN attempt 2 -> pass
        }
        let mut fb = String::new();
        let out = staged_author(&a, &mut job, &mut fb, "ollama:qwen3:8b").await.unwrap();
        assert!(out.is_some(), "simulated RED + retried GREEN must complete: fb={fb}");
        let js = out.unwrap();
        assert_eq!(js["test_cmd"], "bash t/run.sh");
        assert_eq!(js["tests"][0], "sum");
        assert_eq!(String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-list", "--count", &format!("{base}..HEAD")]).current_dir(&repo).output().unwrap().stdout).trim(), "2");
        assert_red_then_green(&repo);
        std::fs::remove_dir_all(dd).unwrap();
    }

    // V3-P2-4: an invalid (no-JSON) RED answer from the simulated agent is handled.
    #[cfg(unix)]
    #[tokio::test]
    async fn v3_p2_4_staged_author_handles_invalid_red_json() {
        let (a, id, dd, _repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        a.sim.lock().unwrap().push_back(Value::Null); // RED returns no JSON
        let mut fb = String::new();
        let out = staged_author(&a, &mut job, &mut fb, "ollama:qwen3:8b").await.unwrap();
        assert!(out.is_none(), "no-JSON RED must not complete");
        assert!(fb.contains("no JSON"), "fb={fb}");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // ===== v4 audit: crash-window state recovery =====

    #[cfg(unix)]
    fn head_sha(repo: &std::path::Path) -> String {
        String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(repo).output().unwrap().stdout).trim().to_string()
    }
    #[cfg(unix)]
    fn count_above(repo: &std::path::Path, base: &str) -> String {
        String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-list", "--count", &format!("{base}..HEAD")]).current_dir(repo).output().unwrap().stdout).trim().to_string()
    }
    #[cfg(unix)]
    fn commit_present(repo: &std::path::Path, sha: &str) -> bool {
        std::process::Command::new("git").args(["cat-file", "-e", &format!("{sha}^{{commit}}")]).current_dir(repo).output().unwrap().status.success()
    }

    // V4 Window A: crash AFTER the RED commit but BEFORE the checkpoint is finalised
    // leaves a PENDING checkpoint (tc/ts, no test_commit). staged_resume must bind it
    // to the real RED commit and continue GREEN — the commit stays accessible, no reset.
    #[cfg(unix)]
    #[tokio::test]
    async fn v4_window_a_crash_after_red_commit_recovers_without_reset() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let (red, _red_files) = red_ok(&a, &mut job, &repo).await;
        // Simulate the crash window: only the PENDING checkpoint exists (no test_commit).
        job.d["staged_red"] = json!({"test_cmd":"bash t/run.sh","tests":["sum"],"title":"t","stage":"pending"});
        job.d.as_object_mut().unwrap().remove("staged_green");
        a.db.jd(&job);
        let br = job.s("br");
        match staged_resume(&a, &mut job, &base, &br).await.unwrap() {
            Resume::Green(s) => assert_eq!(s.test_commit, red, "must bind to the real RED commit"),
            r => panic!("window A must recover as Green, got {}", matches!(r, Resume::Fresh)),
        }
        assert_eq!(head_sha(&repo), red, "RED commit stays on the branch (no reset)");
        assert_eq!(count_above(&repo, &base), "1");
        assert!(commit_present(&repo, &red));
        assert_eq!(job.d["staged_red"]["test_commit"], red, "checkpoint finalised on recovery");
        std::fs::remove_dir_all(dd).unwrap();
    }

    // V4 Window B: a crash that leaves RED+GREEN committed but NO checkpoint and NO
    // discard authorisation must BLOCK (not reset): both commits stay accessible.
    #[cfg(unix)]
    #[tokio::test]
    async fn v4_window_b_crash_without_checkpoint_blocks_without_reset() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let (test_commit, red_files) = red_ok(&a, &mut job, &repo).await;
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        assert!(green_commit(&a, &mut job, &red_files, &test_commit, "bash t/run.sh", &["sum".to_string()], "fix").await.unwrap().is_none());
        let green = head_sha(&repo);
        // Crash state: both checkpoints gone, no discard marker.
        job.d.as_object_mut().unwrap().remove("staged_red");
        job.d.as_object_mut().unwrap().remove("staged_green");
        job.d.as_object_mut().unwrap().remove("staged_discard");
        a.db.jd(&job);
        let br = job.s("br");
        let r = staged_resume(&a, &mut job, &base, &br).await;
        assert!(matches!(r, Err(X::Drop(_))), "must block for manual inspection");
        assert_eq!(head_sha(&repo), green, "HEAD unchanged; no destructive reset");
        assert_eq!(count_above(&repo, &base), "2", "both commits remain accessible");
        assert!(commit_present(&repo, &test_commit) && commit_present(&repo, &green));
        std::fs::remove_dir_all(dd).unwrap();
    }

    // V4 point 5: an INTENTIONAL rejection persists a discard authorisation for the
    // exact HEAD, so the next round may reset (Fresh); a crash (no such marker) blocks.
    #[cfg(unix)]
    #[tokio::test]
    async fn v4_intentional_rejection_authorises_reset_but_crash_blocks() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let (_tc, _rf) = red_ok(&a, &mut job, &repo).await;
        let head = head_sha(&repo);
        let br = job.s("br");
        // No authorisation yet (simulated crash): commit present, no checkpoint -> block.
        job.d.as_object_mut().unwrap().remove("staged_red");
        a.db.jd(&job);
        assert!(matches!(staged_resume(&a, &mut job, &base, &br).await, Err(X::Drop(_))), "crash state must block");
        assert_eq!(head_sha(&repo), head, "blocked state left the branch intact");
        // Intentional rejection authorises discarding exactly this HEAD.
        reject_candidate(&a, &mut job, &head, &base).unwrap();
        assert!(matches!(staged_resume(&a, &mut job, &base, &br).await.unwrap(), Resume::Fresh), "authorised discard resumes Fresh");
        assert!(job.d["staged_discard"].is_null(), "authorisation consumed");
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_discard_requires_durable_grant_and_consumption() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let (head, _) = red_ok(&a, &mut job, &repo).await;
        let br = job.s("br");
        let original = job.d.clone();
        a.db.jset(id, &[("st", json!("review"))]);
        a.db.0.lock().unwrap().execute_batch("create trigger fault after update on jobs begin update jobs set d=old.d where id=new.id; end").unwrap();
        assert!(matches!(reject_candidate(&a,&mut job,&head,&base),Err(X::Defer(_))));
        assert_eq!(job.d,original);
        assert_eq!(a.db.jg(id).unwrap().d,original);
        assert_eq!(head_sha(&repo),head);
        a.db.run("drop trigger fault",pa![]);
        reject_candidate(&a,&mut job,&head,&base).unwrap();
        assert!(job.d["staged_red"].is_null());
        assert_eq!(a.db.jg(id).unwrap().d,job.d);
        a.db.jset(id, &[("st", json!("fix"))]);
        let grant = job.d.clone();
        a.db.0.lock().unwrap().execute_batch("create trigger fault before update on jobs begin select raise(ignore); end").unwrap();
        assert!(matches!(staged_resume(&a,&mut job,&base,&br).await,Err(X::Defer(_))));
        assert_eq!(job.d,grant);
        assert_eq!(a.db.jg(id).unwrap().d,grant);
        assert_eq!(head_sha(&repo),head);
        a.db.run("drop trigger fault",pa![]);
        a.db.run("update jobs set d=json_remove(d,'$.staged_discard') where id=?",pa![id]);
        assert!(matches!(staged_resume(&a,&mut job,&base,&br).await,Err(X::Defer(_))));
        assert_eq!(head_sha(&repo),head);
        job = a.db.jg(id).unwrap();
        assert!(matches!(staged_resume(&a,&mut job,&base,&br).await,Err(X::Drop(_))));
        reject_candidate(&a,&mut job,&head,&base).unwrap();
        assert!(matches!(staged_resume(&a,&mut job,&base,&br).await.unwrap(),Resume::Fresh));
        assert!(a.db.jg(id).unwrap().d["staged_discard"].is_null());
        assert_eq!(head_sha(&repo),head);
        std::fs::remove_dir_all(dd).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_resume_rejects_changed_frozen_identity_without_rewriting_history() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let br = job.s("br");
        let (red, red_files) = red_ok(&a, &mut job, &repo).await;
        let checkpoint = json!({"test_commit":red,"test_cmd":"bash t/run.sh","tests":["sum"],"red_files":red_files,"stage":"committed","title":"t"});
        job.d["staged_red"] = checkpoint.clone();
        a.db.jd(&job);
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        git(&["commit","--amend","-qm","test: different identity"]);
        let changed = head_sha(&repo);
        assert_ne!(changed,red);
        assert!(matches!(staged_resume(&a,&mut job,&base,&br).await,Err(X::Drop(_))));
        assert_eq!(head_sha(&repo),changed);
        assert_eq!(a.db.jg(id).unwrap().d["staged_red"],checkpoint);
        git(&["reset","--hard",&red]);
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 + $2 )); }\n").unwrap();
        assert!(green_commit(&a,&mut job,&red_files,&red,"bash t/run.sh",&["sum".to_string()],"fix").await.unwrap().is_none());
        let green = head_sha(&repo);
        let correct = json!({"commit":green,"js":{"title":"fix","test_cmd":"bash t/run.sh","tests":["sum"]}});
        for bad in [
            json!({"commit":"f".repeat(40),"js":correct["js"]}),
            json!({"commit":green,"js":{"title":"fix","test_cmd":"true","tests":["sum"]}}),
            json!({"commit":green,"js":{"title":"fix","test_cmd":"bash t/run.sh","tests":["other"]}}),
        ] {
            job.d["staged_green"] = bad;
            a.db.jd(&job);
            assert!(matches!(staged_resume(&a,&mut job,&base,&br).await,Err(X::Drop(_))));
            assert_eq!(head_sha(&repo),green);
        }
        job.d["staged_green"] = correct;
        a.db.jd(&job);
        assert!(matches!(staged_resume(&a,&mut job,&base,&br).await.unwrap(),Resume::Finished(_)));
        assert_eq!(head_sha(&repo),green);
        std::fs::remove_dir_all(dd).unwrap();
    }

    // V4 point 7: absent checkpoint with the branch at the base is Fresh; an
    // incoherent checkpoint (corrupt) with commits present blocks without reset.
    #[cfg(unix)]
    #[tokio::test]
    async fn v4_absent_at_base_is_fresh_and_corrupt_with_commits_blocks() {
        let (a, id, dd, repo) = staged_fixture();
        let mut job = a.db.jg(id).unwrap();
        let base = job.s("base");
        let br = job.s("br");
        // Absent checkpoint, HEAD at base -> Fresh.
        assert!(matches!(staged_resume(&a, &mut job, &base, &br).await.unwrap(), Resume::Fresh));
        // Corrupt checkpoint (no tc) with a real commit present -> block, no reset.
        let (red, _rf) = red_ok(&a, &mut job, &repo).await;
        job.d["staged_red"] = json!({"test_commit":red,"stage":"committed"}); // missing tc/tests
        a.db.jd(&job);
        assert!(matches!(staged_resume(&a, &mut job, &base, &br).await, Err(X::Drop(_))), "corrupt checkpoint with commits must block");
        assert_eq!(head_sha(&repo), red, "no reset on corrupt-with-commits");
        std::fs::remove_dir_all(dd).unwrap();
    }

}
