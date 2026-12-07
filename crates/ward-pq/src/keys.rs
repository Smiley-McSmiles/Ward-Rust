use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use getrandom::SysRng;
use ml_kem::{
    DecapsulationKey, EncapsulationKey, KeyExport, MlKem1024, Seed,
    kem::Kem,
};
use rand_core::UnwrapErr;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

use crate::error::{PqError, PqResult};
use crate::types::{
    IdentityState, MAX_PREV_PREKEYS, MLKEM1024_EK_LEN, OpkRecord, PqPrekeyRecord, PubBytes,
    PublicBundle, PublicOpk, PublicPqopk, SecretBytes, SpkRecord, VerifyBundleOutput, b64_decode,
    b64_decode_exact, b64_encode,
};

pub fn random_bytes<const N: usize>() -> PqResult<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| PqError::CryptoFailure(format!("getrandom failed: {e}")))?;
    Ok(buf)
}

pub fn validate_jid(jid: &str) -> PqResult<()> {
    if jid.is_empty() {
        return Err(PqError::InvalidInput("jid must not be empty".into()));
    }
    if jid.len() > u16::MAX as usize {
        return Err(PqError::InvalidInput("jid exceeds u16 length".into()));
    }
    Ok(())
}

pub fn compute_fingerprint(ik_ed_pk: &[u8; 32], ik_x_pk: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ward:pq:0:fp");
    hasher.update(ik_ed_pk);
    hasher.update(ik_x_pk);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use core::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn compute_fingerprint_b64(ik_ed_b64: &str, ik_x_b64: &str) -> PqResult<String> {
    let ik_ed = b64_decode_exact::<32>(ik_ed_b64, "ik_ed")?;
    let ik_x = b64_decode_exact::<32>(ik_x_b64, "ik_x")?;
    Ok(compute_fingerprint(&ik_ed, &ik_x))
}

fn ik_bind_msg(device_id: u32, jid: &str, ik_x_pk: &[u8; 32]) -> PqResult<Vec<u8>> {
    validate_jid(jid)?;
    let jid_bytes = jid.as_bytes();
    let jid_len = u16::try_from(jid_bytes.len())
        .map_err(|_| PqError::InvalidInput("jid too long".into()))?;
    let mut msg = Vec::with_capacity(17 + 4 + 2 + jid_bytes.len() + 32);
    msg.extend_from_slice(b"ward:pq:0:ik-bind");
    msg.extend_from_slice(&device_id.to_be_bytes());
    msg.extend_from_slice(&jid_len.to_be_bytes());
    msg.extend_from_slice(jid_bytes);
    msg.extend_from_slice(ik_x_pk);
    Ok(msg)
}

fn prekey_sig_msg(tag: &[u8], id: u32, key_bytes: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(tag.len() + 4 + key_bytes.len());
    msg.extend_from_slice(tag);
    msg.extend_from_slice(&id.to_be_bytes());
    msg.extend_from_slice(key_bytes);
    msg
}

pub fn verify_ik_bind(
    ik_ed_pk: &[u8; 32],
    device_id: u32,
    jid: &str,
    ik_x_pk: &[u8; 32],
    sig_bytes: &[u8; 64],
) -> PqResult<()> {
    let vk = VerifyingKey::from_bytes(ik_ed_pk)
        .map_err(|e| PqError::InvalidKey(format!("invalid ed25519 key: {e}")))?;
    let sig = Signature::from_bytes(sig_bytes);
    let msg = ik_bind_msg(device_id, jid, ik_x_pk)?;
    vk.verify_strict(&msg, &sig)
        .map_err(|e| PqError::InvalidSignature(format!("ik_bind_sig failed: {e}")))
}

fn verify_tagged_sig(
    vk: &VerifyingKey,
    tag: &[u8],
    id: u32,
    key_bytes: &[u8],
    sig_bytes: &[u8; 64],
    label: &str,
) -> PqResult<()> {
    let sig = Signature::from_bytes(sig_bytes);
    let msg = prekey_sig_msg(tag, id, key_bytes);
    vk.verify_strict(&msg, &sig)
        .map_err(|e| PqError::InvalidSignature(format!("{label} signature failed: {e}")))
}

pub fn generate_x25519_pair() -> PqResult<(SecretBytes<32>, [u8; 32])> {
    let sk_bytes = random_bytes::<32>()?;
    let sk = StaticSecret::from(sk_bytes);
    let pk = PublicKey::from(&sk).to_bytes();
    Ok((SecretBytes(sk_bytes), pk))
}

pub fn x25519_dh(sk_bytes: &[u8; 32], pk_bytes: &[u8; 32]) -> PqResult<SecretBytes<32>> {
    let sk = StaticSecret::from(*sk_bytes);
    let pk = PublicKey::from(*pk_bytes);
    let shared = sk.diffie_hellman(&pk);
    if !shared.was_contributory() {
        return Err(PqError::InvalidKey("non-contributory X25519 DH output".into()));
    }
    let out = shared.to_bytes();
    if out == [0u8; 32] {
        return Err(PqError::InvalidKey("all-zero X25519 DH output".into()));
    }
    Ok(SecretBytes(out))
}

pub fn generate_mlkem_pair() -> PqResult<(SecretBytes<64>, Vec<u8>)> {
    let (dk, ek) = MlKem1024::generate_keypair();
    let mut seed = dk
        .to_seed()
        .ok_or_else(|| PqError::CryptoFailure("ml-kem missing seed".into()))?;
    let seed_arr: [u8; 64] = seed
        .as_slice()
        .try_into()
        .map_err(|_| PqError::Internal("unexpected ml-kem seed length".into()))?;
    seed.zeroize();
    let ek_bytes = ek.to_bytes().as_slice().to_vec();
    if ek_bytes.len() != MLKEM1024_EK_LEN {
        return Err(PqError::Internal("unexpected ml-kem ek length".into()));
    }
    Ok((SecretBytes(seed_arr), ek_bytes))
}

pub fn parse_mlkem_ek(ek_bytes: &[u8]) -> PqResult<EncapsulationKey<MlKem1024>> {
    if ek_bytes.len() != MLKEM1024_EK_LEN {
        return Err(PqError::InvalidKey(format!(
            "ml-kem-1024 ek must be {MLKEM1024_EK_LEN} bytes, got {}",
            ek_bytes.len()
        )));
    }
    let arr = ek_bytes
        .try_into()
        .map_err(|_| PqError::InvalidKey("invalid ml-kem-1024 ek slice".into()))?;
    EncapsulationKey::<MlKem1024>::new(arr)
        .map_err(|_| PqError::InvalidKey("invalid ml-kem-1024 encapsulation key".into()))
}

pub fn mlkem_dk_from_seed(seed: &SecretBytes<64>) -> DecapsulationKey<MlKem1024> {
    let mut arr = Seed::default();
    arr.copy_from_slice(&seed.0);
    let dk = DecapsulationKey::<MlKem1024>::from_seed(arr);
    arr.zeroize();
    dk
}

fn make_spk(signing_key: &SigningKey, id: u32) -> PqResult<SpkRecord> {
    let (sk, pk) = generate_x25519_pair()?;
    let msg = prekey_sig_msg(b"ward:pq:0:spk", id, &pk);
    let sig = signing_key.sign(&msg).to_bytes();
    Ok(SpkRecord { id, sk, pk, sig })
}

fn make_pq_prekey(signing_key: &SigningKey, tag: &[u8], id: u32) -> PqResult<PqPrekeyRecord> {
    let (seed, ek) = generate_mlkem_pair()?;
    let msg = prekey_sig_msg(tag, id, &ek);
    let sig = signing_key.sign(&msg).to_bytes();
    Ok(PqPrekeyRecord {
        id,
        seed,
        ek: PubBytes(ek),
        sig,
    })
}

fn make_opk(id: u32) -> PqResult<OpkRecord> {
    let (sk, pk) = generate_x25519_pair()?;
    Ok(OpkRecord { id, sk, pk })
}

pub fn init_identity(
    device_id: u32,
    own_jid: &str,
    num_opks: u32,
    num_pqopks: u32,
) -> PqResult<(IdentityState, PublicBundle)> {
    validate_jid(own_jid)?;
    if num_opks > 1000 || num_pqopks > 1000 {
        return Err(PqError::InvalidInput("excessive prekey count requested".into()));
    }

    let mut csprng = UnwrapErr(SysRng);
    let signing_key = SigningKey::generate(&mut csprng);
    let mut ik_ed_sk_arr = signing_key.to_bytes();
    let ik_ed_pk = signing_key.verifying_key().to_bytes();

    let (ik_x_sk, ik_x_pk) = generate_x25519_pair()?;
    let bind_msg = ik_bind_msg(device_id, own_jid, &ik_x_pk)?;
    let ik_bind_sig = signing_key.sign(&bind_msg).to_bytes();
    let fingerprint = compute_fingerprint(&ik_ed_pk, &ik_x_pk);

    let spk = make_spk(&signing_key, 1)?;
    let pqspk = make_pq_prekey(&signing_key, b"ward:pq:0:pqspk", 1)?;

    let mut opks = Vec::with_capacity(num_opks as usize);
    for idx in 1..=num_opks {
        opks.push(make_opk(idx)?);
    }

    let mut pqopks = Vec::with_capacity(num_pqopks as usize);
    for idx in 1..=num_pqopks {
        pqopks.push(make_pq_prekey(&signing_key, b"ward:pq:0:pqopk", idx)?);
    }

    let state = IdentityState {
        version: 1,
        device_id,
        own_jid: own_jid.to_string(),
        ik_ed_sk: SecretBytes(ik_ed_sk_arr),
        ik_ed_pk,
        ik_x_sk,
        ik_x_pk,
        ik_bind_sig,
        fingerprint,
        spk,
        prev_spks: Vec::new(),
        pqspk,
        prev_pqspks: Vec::new(),
        opks,
        pqopks,
        next_spk_id: 2,
        next_pqspk_id: 2,
        next_opk_id: num_opks + 1,
        next_pqopk_id: num_pqopks + 1,
    };
    ik_ed_sk_arr.zeroize();

    let bundle = export_bundle(&state, own_jid)?;
    Ok((state, bundle))
}

pub fn export_bundle(state: &IdentityState, own_jid: &str) -> PqResult<PublicBundle> {
    validate_jid(own_jid)?;
    if state.own_jid != own_jid {
        return Err(PqError::InvalidInput(format!(
            "own_jid mismatch: state has {}, got {own_jid}",
            state.own_jid
        )));
    }
    Ok(PublicBundle {
        device_id: state.device_id,
        ik_ed: b64_encode(&state.ik_ed_pk),
        ik_x: b64_encode(&state.ik_x_pk),
        ik_bind_sig: b64_encode(&state.ik_bind_sig),
        fingerprint: state.fingerprint.clone(),
        spk_id: state.spk.id,
        spk: b64_encode(&state.spk.pk),
        spks: b64_encode(&state.spk.sig),
        pqspk_id: state.pqspk.id,
        pqspk: b64_encode(&state.pqspk.ek.0),
        pqspks: b64_encode(&state.pqspk.sig),
        opks: state
            .opks
            .iter()
            .map(|o| PublicOpk {
                id: o.id,
                pk: b64_encode(&o.pk),
            })
            .collect(),
        pqopks: state
            .pqopks
            .iter()
            .map(|p| PublicPqopk {
                id: p.id,
                ek: b64_encode(&p.ek.0),
                sig: b64_encode(&p.sig),
            })
            .collect(),
    })
}

pub fn rotate_prekeys(
    state: &mut IdentityState,
    own_jid: &str,
    min_opks: u32,
    target_opks: u32,
    min_pqopks: u32,
    target_pqopks: u32,
    rotate_spk: bool,
    rotate_pqspk: bool,
) -> PqResult<(PublicBundle, bool)> {
    validate_jid(own_jid)?;
    if state.own_jid != own_jid {
        return Err(PqError::InvalidInput(format!(
            "own_jid mismatch: state has {}, got {own_jid}",
            state.own_jid
        )));
    }
    if target_opks > 1000 || target_pqopks > 1000 {
        return Err(PqError::InvalidInput("excessive target prekey count".into()));
    }

    let signing_key = SigningKey::from_bytes(&state.ik_ed_sk.0);
    let mut changed = false;

    if rotate_spk {
        let new_id = state.next_spk_id;
        state.next_spk_id = state
            .next_spk_id
            .checked_add(1)
            .ok_or_else(|| PqError::Protocol("spk id overflow".into()))?;
        let new_spk = make_spk(&signing_key, new_id)?;
        let old_spk = core::mem::replace(&mut state.spk, new_spk);
        state.prev_spks.push(old_spk);
        while state.prev_spks.len() > MAX_PREV_PREKEYS {
            state.prev_spks.remove(0);
        }
        changed = true;
    }

    if rotate_pqspk {
        let new_id = state.next_pqspk_id;
        state.next_pqspk_id = state
            .next_pqspk_id
            .checked_add(1)
            .ok_or_else(|| PqError::Protocol("pqspk id overflow".into()))?;
        let new_pqspk = make_pq_prekey(&signing_key, b"ward:pq:0:pqspk", new_id)?;
        let old_pqspk = core::mem::replace(&mut state.pqspk, new_pqspk);
        state.prev_pqspks.push(old_pqspk);
        while state.prev_pqspks.len() > MAX_PREV_PREKEYS {
            state.prev_pqspks.remove(0);
        }
        changed = true;
    }

    if (state.opks.len() as u32) < min_opks {
        while (state.opks.len() as u32) < target_opks {
            let new_id = state.next_opk_id;
            state.next_opk_id = state
                .next_opk_id
                .checked_add(1)
                .ok_or_else(|| PqError::Protocol("opk id overflow".into()))?;
            state.opks.push(make_opk(new_id)?);
            changed = true;
        }
    }

    if (state.pqopks.len() as u32) < min_pqopks {
        while (state.pqopks.len() as u32) < target_pqopks {
            let new_id = state.next_pqopk_id;
            state.next_pqopk_id = state
                .next_pqopk_id
                .checked_add(1)
                .ok_or_else(|| PqError::Protocol("pqopk id overflow".into()))?;
            state
                .pqopks
                .push(make_pq_prekey(&signing_key, b"ward:pq:0:pqopk", new_id)?);
            changed = true;
        }
    }

    let bundle = export_bundle(state, own_jid)?;
    Ok((bundle, changed))
}

#[derive(Clone, Debug)]
pub struct VerifiedBundle {
    pub ik_ed: [u8; 32],
    pub ik_x: [u8; 32],
    pub fingerprint: String,
    pub spk_id: u32,
    pub spk: [u8; 32],
    pub pqspk_id: u32,
    pub pqspk: Vec<u8>,
    pub opks: Vec<(u32, [u8; 32])>,
    pub pqopks: Vec<(u32, Vec<u8>)>,
}

pub fn parse_and_verify_bundle(
    own_jid: &str,
    peer_jid: &str,
    peer_device_id: u32,
    bundle: &PublicBundle,
) -> PqResult<VerifiedBundle> {
    validate_jid(own_jid)?;
    validate_jid(peer_jid)?;
    if bundle.device_id != peer_device_id {
        return Err(PqError::InvalidInput(format!(
            "bundle device_id {} does not match peer_device_id {}",
            bundle.device_id, peer_device_id
        )));
    }

    let ik_ed = b64_decode_exact::<32>(&bundle.ik_ed, "ik_ed")?;
    let ik_x = b64_decode_exact::<32>(&bundle.ik_x, "ik_x")?;
    let ik_bind_sig = b64_decode_exact::<64>(&bundle.ik_bind_sig, "ik_bind_sig")?;

    verify_ik_bind(&ik_ed, peer_device_id, peer_jid, &ik_x, &ik_bind_sig)?;
    let vk = VerifyingKey::from_bytes(&ik_ed)
        .map_err(|e| PqError::InvalidKey(format!("invalid ed25519 key: {e}")))?;

    let computed_fp = compute_fingerprint(&ik_ed, &ik_x);
    if !bundle.fingerprint.is_empty() && bundle.fingerprint != computed_fp {
        return Err(PqError::InvalidSignature(
            "bundle fingerprint does not match identity keys".into(),
        ));
    }

    let spk = b64_decode_exact::<32>(&bundle.spk, "spk")?;
    let spks = b64_decode_exact::<64>(&bundle.spks, "spks")?;
    verify_tagged_sig(&vk, b"ward:pq:0:spk", bundle.spk_id, &spk, &spks, "spk")?;

    let pqspk = b64_decode(&bundle.pqspk)?;
    let _ = parse_mlkem_ek(&pqspk)?;
    let pqspks = b64_decode_exact::<64>(&bundle.pqspks, "pqspks")?;
    verify_tagged_sig(
        &vk,
        b"ward:pq:0:pqspk",
        bundle.pqspk_id,
        &pqspk,
        &pqspks,
        "pqspk",
    )?;

    let mut opks = Vec::with_capacity(bundle.opks.len());
    for opk in &bundle.opks {
        let pk = b64_decode_exact::<32>(&opk.pk, "opk")?;
        opks.push((opk.id, pk));
    }

    let mut pqopks = Vec::with_capacity(bundle.pqopks.len());
    for pqopk in &bundle.pqopks {
        let ek = b64_decode(&pqopk.ek)?;
        let _ = parse_mlkem_ek(&ek)?;
        let sig = b64_decode_exact::<64>(&pqopk.sig, "pqopk.sig")?;
        verify_tagged_sig(
            &vk,
            b"ward:pq:0:pqopk",
            pqopk.id,
            &ek,
            &sig,
            "pqopk",
        )?;
        pqopks.push((pqopk.id, ek));
    }

    Ok(VerifiedBundle {
        ik_ed,
        ik_x,
        fingerprint: computed_fp,
        spk_id: bundle.spk_id,
        spk,
        pqspk_id: bundle.pqspk_id,
        pqspk,
        opks,
        pqopks,
    })
}

pub fn verify_bundle_output(
    own_jid: &str,
    peer_jid: &str,
    peer_device_id: u32,
    bundle_json: &str,
) -> PqResult<VerifyBundleOutput> {
    validate_jid(own_jid)?;
    validate_jid(peer_jid)?;
    let bundle: PublicBundle = match serde_json::from_str(bundle_json) {
        Ok(b) => b,
        Err(e) => {
            return Ok(VerifyBundleOutput {
                valid: false,
                fingerprint: None,
                reason: Some(format!("invalid bundle JSON: {e}")),
            });
        }
    };
    match parse_and_verify_bundle(own_jid, peer_jid, peer_device_id, &bundle) {
        Ok(verified) => Ok(VerifyBundleOutput {
            valid: true,
            fingerprint: Some(verified.fingerprint),
            reason: None,
        }),
        Err(err) => Ok(VerifyBundleOutput {
            valid: false,
            fingerprint: None,
            reason: Some(err.to_string()),
        }),
    }
}
