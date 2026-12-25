//! Private, immutable source material for an explicitly enabled multipart input.
//! A possibly sent piece is advanced only by a matching native acknowledgement.
use super::*;
use crate::{
    continuity::{digest, split_input, NodePair},
    prompt::{self, Image},
    receipt::Authorization,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::TransactionBehavior;

const INVALID: &str = "Stored input evidence is incomplete or inconsistent. Nothing was resent.";

pub(crate) struct InputPlan {
    pub group: String,
    pub body: String,
    pub images: Vec<Image>,
    pub limit: usize,
    pub owner: Option<Authorization>,
    pub acked: usize,
}
fn fingerprint(body: &str, images: &[u8], owner: Option<&str>, limit: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for value in [body.as_bytes(), images, owner.unwrap_or("").as_bytes()] {
        hash.update((value.len() as u64).to_be_bytes());
        hash.update(value);
    }
    hash.update((limit as u64).to_be_bytes());
    format!("{:x}", hash.finalize())
}
impl InputPlan {
    pub fn save(
        r: &Receipt,
        nodes: &NodePair,
        body: String,
        images: Vec<Image>,
        limit: usize,
    ) -> Result<Self, Failure> {
        let parts = split_input(&body, limit)?;
        let group = uuid::Uuid::new_v4().simple().to_string();
        let data = serde_json::to_vec(
            &images
                .iter()
                .map(|v| (&v.mime, STANDARD.encode(&v.bytes)))
                .collect::<Vec<_>>(),
        )
        .map_err(err)?;
        let owner = r
            .authorization
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(err)?;
        let mut db = journal_db(&r.journal)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        tx.execute(
            "INSERT INTO input_groups VALUES(?,?,?,?,?,?,?)",
            params![
                group,
                r.run,
                body,
                data,
                fingerprint(&body, &data, owner.as_deref(), limit),
                owner,
                limit
            ],
        )
        .map_err(err)?;
        {
            let mut stmt = tx
                .prepare("INSERT INTO input_chunks VALUES(?,?,?,?,?,?,'pending',?)")
                .map_err(err)?;
            for (i, part) in parts.iter().enumerate() {
                stmt.execute(params![
                    group,
                    r.session,
                    nodes.user,
                    i + 1,
                    parts.len(),
                    digest(part),
                    now()
                ])
                .map_err(err)?;
            }
        }
        tx.commit().map_err(err)?;
        Ok(Self {
            group,
            body,
            images,
            limit,
            owner: r.authorization.clone(),
            acked: 0,
        })
    }
    pub fn load(r: &Receipt, cp: &Checkpoint) -> Result<Self, Failure> {
        let db = read_db(&r.journal)?;
        let (group,body,data,hash,owner,limit):(String,String,Vec<u8>,String,Option<String>,usize)=db.query_row(
            "SELECT group_id,body,images,digest,owner,chunk_limit FROM input_groups WHERE run_id=?",[&r.run],
            |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?))).map_err(|_|INVALID)?;
        if !(1024..=262_144).contains(&limit)
            || hash != fingerprint(&body, &data, owner.as_deref(), limit)
        {
            return Err(INVALID.into());
        }
        let owner = owner
            .map(|v| serde_json::from_str(&v))
            .transpose()
            .map_err(|_| INVALID)?;
        let encoded: Vec<(String, String)> = serde_json::from_slice(&data).map_err(|_| INVALID)?;
        let mut images = Vec::new();
        let mut bytes = 0;
        for (mime, data) in encoded {
            let raw = STANDARD.decode(data).map_err(|_| INVALID)?;
            bytes += raw.len();
            if !matches!(mime.as_str(), "image/png" | "image/jpeg")
                || raw.len() > prompt::MAX_IMAGE
                || bytes > prompt::MAX_TOTAL
                || images.len() >= prompt::MAX_IMAGES
            {
                return Err(INVALID.into());
            }
            images.push(Image { mime, bytes: raw });
        }
        let parts = split_input(&body, limit)?;
        let mut stmt=db.prepare("SELECT chunk_index,total_chunks,sha256,state FROM input_chunks WHERE group_id=? AND session_id=? AND node_id=? ORDER BY chunk_index").map_err(err)?;
        let mut rows = stmt
            .query(params![group, r.session, cp.nodes.user])
            .map_err(err)?;
        let mut acked = 0;
        let stage = cp.stage.ok_or(INVALID)?;
        for (i, part) in parts.iter().enumerate() {
            let row = rows.next().map_err(err)?.ok_or(INVALID)?;
            let index = i + 1;
            let state: String = row.get(3).map_err(err)?;
            if row.get::<_, usize>(0).map_err(err)? != index
                || row.get::<_, usize>(1).map_err(err)? != parts.len()
                || row.get::<_, String>(2).map_err(err)? != digest(part)
            {
                return Err(INVALID.into());
            }
            match state.as_str() {
                "acked" if index == acked + 1 && index <= stage => acked += 1,
                "uncertain" if index == stage && index == acked + 1 => {}
                "pending" if index > stage => {}
                _ => return Err(INVALID.into()),
            }
        }
        if rows.next().map_err(err)?.is_some() || stage >= parts.len() || stage == 0 {
            return Err(INVALID.into());
        }
        Ok(Self {
            group,
            body,
            images,
            limit,
            owner,
            acked,
        })
    }
    pub fn acknowledge(
        &self,
        r: &Receipt,
        index: usize,
        total: usize,
        part: &Part,
    ) -> Result<(), Failure> {
        if part.index != Some(1)
            || !part.final_part
            || part
                .body
                .strip_prefix("DOTS-ACK ")
                .or_else(|| part.body.strip_prefix("T3-ACK "))
                != Some(format!("{} {index}/{total}", self.group).as_str())
        {
            return Err("Input ACK did not match. No later fragment was submitted.".into());
        }
        let c = r.correlation.as_ref().ok_or(INVALID)?;
        let mut db = journal_db(&r.journal)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        let n=tx.execute("UPDATE input_chunks SET state='acked',updated=? WHERE group_id=? AND chunk_index=? AND total_chunks=? AND state='uncertain'
            AND EXISTS(SELECT 1 FROM native_attempts a JOIN reply_checkpoints p ON a.id=p.latest_run_id
            WHERE p.root_run_id=? AND p.session_id=input_chunks.session_id AND a.stage=input_chunks.chunk_index AND a.head=? AND a.tail=? AND a.kind='input')",
            params![now(),self.group,index,total,r.run,c.head,c.tail]).map_err(err)?;
        if n != 1 {
            return Err(INVALID.into());
        }
        tx.execute(
            "UPDATE native_attempts SET state='acked' WHERE head=? AND tail=?",
            params![c.head, c.tail],
        )
        .map_err(err)?;
        tx.execute(
            "UPDATE reply_checkpoints SET status='staging',updated=? WHERE root_run_id=?",
            params![now(), r.run],
        )
        .map_err(err)?;
        tx.commit().map_err(err)
    }
}
