//! Chat messaging and conversation management commands.

use crate::error::AppError;
use std::collections::HashSet;
use std::sync::Arc;

use tauri::{Emitter, State};

use crate::protocol::{self, PacketType};
use crate::state::{AppState, PeerConnection};
use crate::storage::MessageStore;

use super::util;
use super::{ChatMessage, ConversationListItem, MessageDeliveryStatus};

use crate::protocol::MessageReactionData;

/// Send a text message to a connected peer.
/// If the peer is offline, the message is queued locally with `delivered=0`
/// and sent automatically after a later authenticated connection is established.
#[tauri::command]
pub async fn send_message(
    app_handle: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    content: String,
) -> Result<ChatMessage, AppError> {
    if content.len() > protocol::MAX_TEXT_MESSAGE_SIZE {
        return Err(AppError::invalid(format!(
            "message too large: {} bytes exceeds {} byte limit",
            content.len(),
            protocol::MAX_TEXT_MESSAGE_SIZE
        )));
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let history = *state.history_enabled.read().await;
    let (ephemeral_mode, storage_cap) = {
        let cfg = state.security_config.read().await;
        (cfg.ephemeral_mode, cfg.effective_storage_cap())
    };
    let persist = history && !ephemeral_mode;
    let msg_id = uuid::Uuid::new_v4().to_string();

    // Keep the ID stable if the write fails partway through and the message
    // later has to be retried from the local queue.
    let (msg_id, delivered) = match state.peer_connection(&peer_key_hex).await {
        Some(conn_arc) => {
            let mut conn = conn_arc.lock().await;
            let PeerConnection {
                session,
                write_half,
                ..
            } = &mut *conn;
            match session
                .send_text_with_id_and_timer(write_half, &msg_id, &content, None, now)
                .await
            {
                Ok(()) => (msg_id.clone(), true),
                Err(e) => {
                    tracing::warn!(peer = %peer_key_hex, error = %e, "send failed, queuing offline");
                    (msg_id.clone(), false)
                }
            }
        }
        None => {
            tracing::info!(peer = %peer_key_hex, "peer not connected, queuing message");
            (msg_id.clone(), false)
        }
    };

    if !delivered && !persist {
        return Err(AppError::not_connected(
            "peer is offline and message history is disabled, so this message was not queued",
        ));
    }

    let mut queued = false;
    if persist {
        state
            .ensure_message_store(&state.data_dir)
            .await
            .map_err(|e| AppError::storage(format!("message store init: {e}")))?;

        let sk = state.storage_key.read().await;
        let ms = state.message_store.lock().await;
        if let (Some(store), Some(key)) = (ms.as_ref(), sk.as_ref()) {
            // A user can fill their own disk by sending, so this write path is
            // bounded exactly like the inbound one.
            crate::maintenance::enforce_cap(&app_handle, store, storage_cap);
            if let Some(peer_bytes) = util::decode_peer_key_logged(&peer_key_hex) {
                let _ = store.ensure_conversation(&peer_key_hex, &peer_bytes);
                match store.store_message_secure(
                    &msg_id,
                    &peer_key_hex,
                    "sent",
                    content.as_bytes(),
                    now as i64,
                    None,
                    delivered,
                    key,
                ) {
                    Ok(()) => queued = !delivered,
                    Err(e) => {
                        tracing::error!(error = %e, "failed to persist message");
                        if !delivered {
                            return Err(AppError::storage(format!(
                                "could not queue message for offline peer: {e}"
                            )));
                        }
                    }
                }
            }
        }
    }

    if !delivered && !queued {
        return Err(AppError::storage(
            "could not queue message for offline peer: storage key is unavailable",
        ));
    }

    Ok(
        ChatMessage::new(msg_id, content, "sent".to_string(), now).with_delivery_status(
            if queued {
                MessageDeliveryStatus::Queued
            } else {
                MessageDeliveryStatus::Sent
            },
        ),
    )
}

/// Load message history for a peer.
/// Supports cursor-based pagination: pass `before_timestamp` to load messages
/// older than that timestamp (the oldest message currently displayed).
#[tauri::command]
pub async fn load_messages(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    limit: Option<i64>,
    before_timestamp: Option<i64>,
) -> Result<Vec<ChatMessage>, AppError> {
    // Lazy init: open message store on first load if not already opened
    state
        .ensure_message_store(&state.data_dir)
        .await
        .map_err(|e| AppError::storage(format!("message store init: {e}")))?;

    let sk = state.storage_key.read().await;
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    let key = sk.as_ref().ok_or("storage key not available")?;

    // `limit` arrives from the webview and is never validated there. An
    // unclamped value is not just a big query: it becomes the bind-variable
    // count in `get_reactions`'s `IN (...)` list, and past
    // `SQLITE_MAX_VARIABLE_NUMBER` the prepare fails — at which point the
    // `.unwrap_or_default()` below silently drops *every* reaction on the page.
    let limit = limit.unwrap_or(100).clamp(1, 500);

    let stored = if let Some(before) = before_timestamp {
        store
            .load_messages_before(&peer_key_hex, before, limit)
            .map_err(|e| AppError::invalid(format!("failed to load older messages: {e}")))?
    } else {
        store
            .load_messages(&peer_key_hex, limit)
            .map_err(|e| AppError::invalid(format!("failed to load messages: {e}")))?
    };

    let mut messages = Vec::with_capacity(stored.len());
    let msg_ids: Vec<String> = stored.iter().map(|m| m.id.clone()).collect();

    // Load reactions for all messages at once
    let all_reactions = store.get_reactions(&msg_ids, Some(key)).unwrap_or_default();

    for m in stored {
        // A decrypt failure is reported as a flag on the message, not as its text.
        // Writing "[encrypted]" into `content` made an unreadable row
        // indistinguishable from a message whose plaintext was literally that
        // string, and hid the difference between a wrong key, a shredded key
        // and corruption — the three cases a user needs to tell apart.
        let (content, decrypt_failed) = match MessageStore::decrypt_stored_content(
            &m.content_encrypted,
            &m.content_nonce,
            m.content_key_wrapped.as_deref(),
            key,
        ) {
            Ok(bytes) => (String::from_utf8_lossy(&bytes).to_string(), false),
            Err(e) => {
                tracing::warn!(
                    message_id = %m.id,
                    error = %e,
                    "stored message could not be decrypted; surfacing as unreadable"
                );
                (String::new(), true)
            }
        };

        // Build reactions map: reaction → [peer_key_hex, ...]
        let mut reactions: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        if let Some(msg_reactions) = all_reactions.get(&m.id) {
            for (rxn, peer, _ts) in msg_reactions {
                reactions.entry(rxn.clone()).or_default().push(peer.clone());
            }
        }

        let delivery_status = if m.delivered {
            MessageDeliveryStatus::Sent
        } else {
            MessageDeliveryStatus::Queued
        };
        messages.push(
            ChatMessage::new(m.id, content, m.direction, m.timestamp as u64)
                .with_read_at(m.read_at)
                .with_edited_at(m.edited_at)
                .with_deleted(m.deleted)
                .with_expires_at(m.expires_at)
                .with_reactions(reactions)
                .with_decrypt_failed(decrypt_failed)
                .with_delivery_status(delivery_status),
        );
    }
    Ok(messages)
}

/// List all conversations with metadata.
#[tauri::command]
pub async fn list_conversations(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<ConversationListItem>, AppError> {
    // Snapshot the connected-peer set and drop the connection-map guard before
    // taking the storage locks. Holding it across the message-store work
    // blocked every connection writer in the process for the duration of a
    // full-table scan plus a per-conversation decrypt.
    let connected: HashSet<String> = state.connections.read().await.keys().cloned().collect();
    let sk = state.storage_key.read().await;

    // Lazy init: open message store on first list if not already opened
    let _ = state.ensure_message_store(&state.data_dir).await;

    let ms = state.message_store.lock().await;
    let store = match ms.as_ref() {
        Some(s) => s,
        None => return Ok(Vec::new()),
    };

    let convos = store
        .list_conversations()
        .map_err(|e| AppError::invalid(format!("failed to list conversations: {e}")))?;

    let mut items = Vec::with_capacity(convos.len());
    for c in convos {
        let peer_key_hex = hex::encode(&c.peer_id);
        let is_online = connected.contains(&c.id);

        // Try to decrypt the last message for a preview
        let last_message_preview = if let Some(key) = sk.as_ref() {
            store
                .load_messages(&c.id, 1)
                .ok()
                .and_then(|msgs| msgs.into_iter().last())
                .and_then(|m| {
                    MessageStore::decrypt_stored_content(
                        &m.content_encrypted,
                        &m.content_nonce,
                        m.content_key_wrapped.as_deref(),
                        key,
                    )
                    .ok()
                    .map(|bytes| {
                        let text = String::from_utf8_lossy(&bytes).to_string();
                        util::truncate_utf8(&text, 80, "…")
                    })
                })
        } else {
            None
        };

        items.push(ConversationListItem {
            id: c.id,
            peer_key_hex,
            display_name: c.display_name,
            peer_display_name: c.peer_display_name,
            last_message_at: c.last_message_at,
            last_message_preview,
            message_count: c.message_count,
            is_online,
            auto_delete_at: c.auto_delete_at,
            retention_policy: c.retention_policy,
            created_at: c.created_at,
            is_favorite: c.is_favorite.unwrap_or(false),
            archived: c.archived.unwrap_or(false),
            unread_count: c.unread_count,
        });
    }

    Ok(items)
}

/// Rename a conversation (local display name).
#[tauri::command]
pub async fn rename_conversation(
    state: State<'_, Arc<AppState>>,
    conversation_id: String,
    display_name: String,
) -> Result<(), AppError> {
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    store
        .rename_conversation(&conversation_id, &display_name)
        .map_err(|e| AppError::invalid(format!("rename failed: {e}")))
}

/// Delete a conversation and all its messages (securely).
#[tauri::command]
pub async fn delete_conversation_cmd(
    state: State<'_, Arc<AppState>>,
    conversation_id: String,
) -> Result<(), AppError> {
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    store
        .delete_conversation(&conversation_id)
        .map_err(|e| AppError::storage(format!("delete failed: {e}")))
}

/// Set per-conversation retention policy.
/// `policy`: "none", "delete", or "export"
/// `duration_secs`: seconds until auto-action (null for "none")
#[tauri::command]
pub async fn set_conversation_retention(
    state: State<'_, Arc<AppState>>,
    conversation_id: String,
    policy: String,
    duration_secs: Option<i64>,
) -> Result<(), AppError> {
    let valid_policies = ["none", "delete", "export"];
    if !valid_policies.contains(&policy.as_str()) {
        return Err(AppError::invalid(format!(
            "invalid policy: {policy}. Must be one of: none, delete, export"
        )));
    }
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    store
        .set_conversation_retention(&conversation_id, &policy, duration_secs)
        .map_err(|e| AppError::invalid(format!("retention update failed: {e}")))
}

/// Send conversation naming metadata to a connected peer.
/// This tells the peer what name we chose for ourselves and what name we suggest for them.
#[tauri::command]
pub async fn send_conversation_names(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    my_name: String,
    their_name: String,
) -> Result<(), AppError> {
    let conn_arc = state
        .peer_connection(&peer_key_hex)
        .await
        .ok_or("no connection to this peer")?;
    let mut conn = conn_arc.lock().await;
    let PeerConnection {
        session,
        write_half,
        ..
    } = &mut *conn;
    session
        .send_conversation_meta(&mut *write_half, &my_name, &their_name)
        .await
        .map_err(|e| AppError::invalid(format!("failed to send conversation meta: {e}")))
}

/// Export a conversation as an encrypted JSON file.
/// The export is encrypted with the same storage key (XChaCha20-Poly1305)
/// so it can only be read by someone with the vault passphrase.
#[tauri::command]
pub async fn export_conversation(
    state: State<'_, Arc<AppState>>,
    conversation_id: String,
    export_path: String,
) -> Result<String, AppError> {
    let sk = state.storage_key.read().await;
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    let key = sk.as_ref().ok_or("storage key not available")?;

    // Get conversation metadata
    let conv = store
        .get_conversation(&conversation_id)
        .map_err(|e| AppError::invalid(format!("failed to get conversation: {e}")))?
        .ok_or("conversation not found")?;

    // Load all messages
    let messages = store
        .export_conversation_messages(&conversation_id)
        .map_err(|e| AppError::invalid(format!("failed to export messages: {e}")))?;

    // Build the export payload (messages stay encrypted — the export
    // is a faithful copy of the encrypted blobs plus metadata)
    let export_data = serde_json::json!({
        "version": "m2m-export-v1",
        "conversation_id": conversation_id,
        "display_name": conv.display_name,
        "peer_display_name": conv.peer_display_name,
        "created_at": conv.created_at,
        "exported_at": chrono::Utc::now().timestamp(),
        "message_count": messages.len(),
        "messages": messages.iter().map(|m| {
            serde_json::json!({
                "id": m.id,
                "direction": m.direction,
                "content_encrypted": base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    &m.content_encrypted,
                ),
                "content_nonce": base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    &m.content_nonce,
                ),
                "timestamp": m.timestamp,
            })
        }).collect::<Vec<_>>(),
    });

    // Serialize the JSON, then encrypt the entire export with the storage key
    let export_json = serde_json::to_vec_pretty(&export_data)
        .map_err(|e| AppError::serialization(format!("serialization failed: {e}")))?;
    let (nonce, ciphertext) = util::crypto_encrypt_storage(&export_json, key, util::AAD_EXPORT)?;

    // Build the final file: nonce (24 bytes) || ciphertext
    let mut file_data = Vec::with_capacity(nonce.len() + ciphertext.len());
    file_data.extend_from_slice(&nonce);
    file_data.extend_from_slice(&ciphertext);

    std::fs::write(&export_path, &file_data)
        .map_err(|e| AppError::invalid(format!("failed to write export: {e}")))?;

    Ok(export_path)
}

// ─── Reactions ──────────────────────────────────────────────────────────────

/// Send a reaction (emoji) on a message.
#[tauri::command]
pub async fn send_reaction(
    app_handle: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    message_id: String,
    reaction: String,
) -> Result<(), AppError> {
    if reaction.len() > 10 {
        return Err(AppError::invalid("reaction too long"));
    }

    // Store locally first (scoped to this conversation — H4).
    // Ephemeral mode: reactions live in RAM only.
    if !state.security_config.read().await.ephemeral_mode {
        // Cap read BEFORE the store lock: taking `security_config` while
        // holding `message_store` nests two write-preferring locks in the wrong
        // order, which is the shape of every deadlock this crate has had.
        let storage_cap = state.security_config.read().await.effective_storage_cap();
        let sk = state.storage_key.read().await;
        let ms = state.message_store.lock().await;
        if let Some(ref store) = *ms {
            store
                .upsert_reaction(
                    &message_id,
                    &reaction,
                    &peer_key_hex,
                    false,
                    &peer_key_hex,
                    sk.as_ref(),
                )
                .map_err(|e| AppError::invalid(format!("failed to store reaction: {e}")))?;
            // A reaction row lands in `messages.db`, so this is a write path for
            // the cap. CLAUDE.md says "every write path calls `enforce_cap`", and
            // `storage.rs` asserts it in a comment — but this one, and the two
            // below it, did not. A peer sending repeated Reaction or MessageEdit
            // frames could therefore grow the store past its ceiling at leisure.
            crate::maintenance::enforce_cap(&app_handle, store, storage_cap);
        }
    }

    // Send to peer via encrypted typed frame
    let conn_arc = state
        .peer_connection(&peer_key_hex)
        .await
        .ok_or("no connection to this peer")?;
    let mut conn = conn_arc.lock().await;
    let data = MessageReactionData {
        message_id,
        reaction,
        remove: false,
    };
    let plaintext = crate::protocol::serialize(&data)
        .map_err(|e| AppError::serialization(format!("serialize reaction: {e}")))?;
    let crate::state::PeerConnection {
        session,
        write_half,
        ..
    } = &mut *conn;
    session
        .send_encrypted_typed(
            write_half,
            crate::protocol::PacketType::MessageReaction,
            &plaintext,
        )
        .await
        .map_err(|e| AppError::invalid(format!("send reaction failed: {e}")))
}

/// Remove a reaction from a message.
#[tauri::command]
pub async fn remove_reaction(
    app_handle: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    message_id: String,
    reaction: String,
) -> Result<(), AppError> {
    // Remove locally (scoped to this conversation — H4). Ephemeral mode: no-op.
    if !state.security_config.read().await.ephemeral_mode {
        let storage_cap = state.security_config.read().await.effective_storage_cap();
        let sk = state.storage_key.read().await;
        let ms = state.message_store.lock().await;
        if let Some(ref store) = *ms {
            store
                .upsert_reaction(
                    &message_id,
                    &reaction,
                    &peer_key_hex,
                    true,
                    &peer_key_hex,
                    sk.as_ref(),
                )
                .map_err(|e| AppError::invalid(format!("failed to remove reaction: {e}")))?;
            // See `send_reaction`: this is a `messages.db` write path, so the cap
            // applies. Removal only shrinks a row, but the cap is enforced per
            // write so the accounting cannot drift either way.
            crate::maintenance::enforce_cap(&app_handle, store, storage_cap);
        }
    }

    // Send remove signal to peer
    let conn_arc = state
        .peer_connection(&peer_key_hex)
        .await
        .ok_or("no connection to this peer")?;
    let mut conn = conn_arc.lock().await;
    let data = MessageReactionData {
        message_id,
        reaction,
        remove: true,
    };
    let plaintext = crate::protocol::serialize(&data)
        .map_err(|e| AppError::serialization(format!("serialize reaction: {e}")))?;
    let crate::state::PeerConnection {
        session,
        write_half,
        ..
    } = &mut *conn;
    session
        .send_encrypted_typed(
            write_half,
            crate::protocol::PacketType::MessageReaction,
            &plaintext,
        )
        .await
        .map_err(|e| AppError::invalid(format!("remove reaction failed: {e}")))
}

// ─── Read Receipts ──────────────────────────────────────────────────────────

/// Mark all unread received messages as read for a conversation.
#[tauri::command]
pub async fn mark_messages_read(
    state: State<'_, Arc<AppState>>,
    conversation_id: String,
) -> Result<u32, AppError> {
    // Ephemeral mode: read state lives in RAM only.
    if state.security_config.read().await.ephemeral_mode {
        return Ok(0);
    }
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    store
        .mark_messages_read(&conversation_id)
        .map_err(|e| AppError::invalid(format!("mark read failed: {e}")))
}

/// Send a message with an optional self-destruct timer.
/// `disappear_after` = seconds until the message auto-deletes (0 = never).
/// If the peer is offline, the message is queued locally with `delivered=0`.
#[tauri::command]
pub async fn send_message_with_timer(
    app_handle: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    content: String,
    disappear_after: Option<u64>,
) -> Result<ChatMessage, AppError> {
    if content.len() > protocol::MAX_TEXT_MESSAGE_SIZE {
        return Err(AppError::invalid(format!(
            "message too large: {} bytes exceeds {} byte limit",
            content.len(),
            protocol::MAX_TEXT_MESSAGE_SIZE
        )));
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (disappear_after, expires_at) =
        protocol::checked_self_destruct_timer(now, disappear_after).map_err(AppError::invalid)?;

    let history = *state.history_enabled.read().await;
    let (ephemeral_mode, storage_cap) = {
        let cfg = state.security_config.read().await;
        (cfg.ephemeral_mode, cfg.effective_storage_cap())
    };
    let persist = history && !ephemeral_mode;
    let msg_id = uuid::Uuid::new_v4().to_string();

    // Try to send via active connection; if offline, queue with delivered=0.
    let (msg_id, delivered) = match state.peer_connection(&peer_key_hex).await {
        Some(conn_arc) => {
            let mut conn = conn_arc.lock().await;
            let PeerConnection {
                session,
                write_half,
                ..
            } = &mut *conn;
            let send_result = if let Some(secs) = disappear_after {
                session
                    .send_text_with_id_and_timer(write_half, &msg_id, &content, Some(secs), now)
                    .await
            } else {
                session
                    .send_text_with_id_and_timer(write_half, &msg_id, &content, None, now)
                    .await
            };
            match send_result {
                Ok(()) => (msg_id.clone(), true),
                Err(e) => {
                    tracing::warn!(peer = %peer_key_hex, error = %e, "send failed, queuing offline");
                    (msg_id.clone(), false)
                }
            }
        }
        None => {
            tracing::info!(peer = %peer_key_hex, "peer not connected, queuing message");
            (msg_id.clone(), false)
        }
    };

    if !delivered && !persist {
        return Err(AppError::not_connected(
            "peer is offline and message history is disabled, so this message was not queued",
        ));
    }

    let mut queued = false;
    if persist {
        state
            .ensure_message_store(&state.data_dir)
            .await
            .map_err(|e| AppError::storage(format!("message store init: {e}")))?;

        let sk = state.storage_key.read().await;
        let ms = state.message_store.lock().await;
        if let (Some(store), Some(key)) = (ms.as_ref(), sk.as_ref()) {
            crate::maintenance::enforce_cap(&app_handle, store, storage_cap);
            if let Some(peer_bytes) = util::decode_peer_key_logged(&peer_key_hex) {
                let _ = store.ensure_conversation(&peer_key_hex, &peer_bytes);
                match store.store_message_secure(
                    &msg_id,
                    &peer_key_hex,
                    "sent",
                    content.as_bytes(),
                    now as i64,
                    expires_at,
                    delivered,
                    key,
                ) {
                    Ok(()) => queued = !delivered,
                    Err(e) => {
                        tracing::error!(error = %e, "failed to persist message");
                        if !delivered {
                            return Err(AppError::storage(format!(
                                "could not queue message for offline peer: {e}"
                            )));
                        }
                    }
                }
            }
        }
    }

    if !delivered && !queued {
        return Err(AppError::storage(
            "could not queue message for offline peer: storage key is unavailable",
        ));
    }

    Ok(ChatMessage::new(msg_id, content, "sent".to_string(), now)
        .with_expires_at(expires_at)
        .with_delivery_status(if queued {
            MessageDeliveryStatus::Queued
        } else {
            MessageDeliveryStatus::Sent
        }))
}

/// Edit a previously-sent message.
#[tauri::command]
pub async fn edit_message(
    app_handle: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    message_id: String,
    new_content: String,
) -> Result<ChatMessage, AppError> {
    if new_content.len() > protocol::MAX_TEXT_MESSAGE_SIZE {
        return Err(AppError::invalid("edited message too large"));
    }

    let conn_arc = state
        .peer_connection(&peer_key_hex)
        .await
        .ok_or("no connection to this peer")?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Validate + persist locally BEFORE sending, so edits to messages we
    // don't own (wrong conversation or not our own sent message) are
    // rejected outright (H4). Ephemeral mode: skip persistence.
    // Snapshot both flags through *separate* statements.
    //
    // This was one expression:
    //   *state.history_enabled.read().await && !state.security_config.read().await.ephemeral_mode
    // which holds the `history_enabled` read guard across the `security_config`
    // acquisition — a `history_enabled ⇄ security_config` nesting, i.e. exactly
    // the cycle class this crate has been bitten by three times. The two
    // `inbound` sites in `commands/network.rs` already write this the correct
    // way; this one did not.
    let history_enabled = *state.history_enabled.read().await;
    let (ephemeral, storage_cap) = {
        let cfg = state.security_config.read().await;
        (cfg.ephemeral_mode, cfg.effective_storage_cap())
    };
    let history = history_enabled && !ephemeral;
    if history {
        let sk = state.storage_key.read().await;
        let ms = state.message_store.lock().await;
        if let (Some(store), Some(key)) = (ms.as_ref(), sk.as_ref()) {
            match store.edit_message_secure(
                &message_id,
                &peer_key_hex,
                "sent",
                new_content.as_bytes(),
                key,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(AppError::invalid("message not found in this conversation"));
                }
                Err(e) => {
                    tracing::error!(error = %e, "failed to persist edited message");
                }
            }
            // An edit re-encrypts AND re-keys the row, so it changes the stored
            // size. Without this the cap was not enforced here at all: a peer
            // sending repeated `MessageEdit` frames could push `messages.db` past
            // its ceiling with no eviction. CLAUDE.md states every write path
            // calls `enforce_cap`, and `storage.rs` asserts it in a comment.
            crate::maintenance::enforce_cap(&app_handle, store, storage_cap);
        }
    }

    // Send edit packet to peer
    {
        let mut conn = conn_arc.lock().await;
        let edit_data = crate::protocol::MessageEditData {
            message_id: message_id.clone(),
            new_content: new_content.clone(),
            edited_at: now,
        };
        let serialized = protocol::serialize(&edit_data)
            .map_err(|e| AppError::serialization(format!("serialization error: {e}")))?;
        let PeerConnection {
            session,
            write_half,
            ..
        } = &mut *conn;
        session
            .send_encrypted_typed(write_half, protocol::PacketType::MessageEdit, &serialized)
            .await
            .map_err(|e| AppError::invalid(format!("send edit failed: {e}")))?;
    }

    Ok(
        ChatMessage::new(message_id, new_content, "sent".to_string(), now)
            .with_edited_at(Some(now as i64)),
    )
}

/// Delete a message (soft-delete — shows placeholder to both sides).
#[tauri::command]
pub async fn delete_message(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    message_id: String,
) -> Result<(), AppError> {
    // Validate ownership locally BEFORE sending: the message must exist in
    // this conversation and be one of our sent messages (H4).
    // Ephemeral mode: no local tombstone is written.
    {
        let ms = state.message_store.lock().await;
        if let Some(ref store) = *ms {
            let owned = store
                .message_in_conversation(&message_id, &peer_key_hex, "sent")
                .map_err(|e| AppError::storage(format!("delete failed: {e}")))?;
            if !owned && !state.security_config.read().await.ephemeral_mode {
                return Err(AppError::invalid("message not found in this conversation"));
            }
        }
    }

    let conn_arc = state
        .peer_connection(&peer_key_hex)
        .await
        .ok_or("no connection to this peer")?;

    // Send delete packet to peer
    {
        let mut conn = conn_arc.lock().await;
        let delete_data = crate::protocol::MessageDeleteData {
            message_id: message_id.clone(),
        };
        let serialized = protocol::serialize(&delete_data)
            .map_err(|e| AppError::serialization(format!("serialization error: {e}")))?;
        let PeerConnection {
            session,
            write_half,
            ..
        } = &mut *conn;
        session
            .send_encrypted_typed(write_half, protocol::PacketType::MessageDelete, &serialized)
            .await
            .map_err(|e| AppError::invalid(format!("send delete failed: {e}")))?;
    }

    Ok(())
}

/// Clean up expired (self-destructed) messages from the database.
#[tauri::command]
pub async fn cleanup_expired_messages(state: State<'_, Arc<AppState>>) -> Result<u32, AppError> {
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    store
        .delete_expired_messages()
        .map_err(|e| AppError::invalid(format!("cleanup failed: {e}")))
}

/// Current storage usage against the configured cap.
///
/// `used_bytes` is read from the O(1) counter, so this is cheap enough to call
/// whenever the settings screen opens. The cap comes from
/// [`SecurityConfig::effective_storage_cap`], which maps an unset or
/// default-constructed config to the 10 GiB default rather than to "no limit".
#[tauri::command]
pub async fn get_storage_usage(state: State<'_, Arc<AppState>>) -> Result<StorageUsage, AppError> {
    let cap = state.security_config.read().await.effective_storage_cap();
    // The store is opened lazily, so a fresh install has none yet. That is a
    // legitimate "0 bytes used", not an error — reporting it as a failure would
    // leave the settings screen blank on first run.
    let used = {
        let ms = state.message_store.lock().await;
        match ms.as_ref() {
            Some(store) => store.stored_bytes().unwrap_or(0),
            None => 0,
        }
    };
    Ok(StorageUsage {
        used_bytes: used,
        cap_bytes: cap,
    })
}

/// Storage usage, as shown in Settings.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StorageUsage {
    pub used_bytes: u64,
    pub cap_bytes: u64,
}

/// Flush all undelivered messages for a peer after a later authenticated connection.
/// Reads queued messages from storage and re-sends them in order.
/// Does NOT take a State reference — called after a connection is authenticated.
pub(crate) async fn flush_offline_queue(
    app_handle: &tauri::AppHandle,
    state: &std::sync::Arc<AppState>,
    peer_key_hex: &str,
) -> Result<u32, AppError> {
    let history_enabled = *state.history_enabled.read().await;
    let ephemeral_mode = state.security_config.read().await.ephemeral_mode;
    if !history_enabled || ephemeral_mode {
        return Ok(0);
    }

    // Make sure message store is available
    state
        .ensure_message_store(&state.data_dir)
        .await
        .map_err(|e| AppError::storage(format!("message store init: {e}")))?;

    let conn_arc = state.peer_connection(peer_key_hex).await.ok_or_else(|| {
        AppError::not_connected("peer disconnected before queued messages flushed")
    })?;
    let mut conn = conn_arc.lock().await;

    // Load and decrypt before sending. The store and key guards are released
    // before socket I/O; the peer connection lock remains held to serialize flushes.
    let decrypted: Vec<(String, String, Option<i64>, i64)> = {
        let sk = state.storage_key.read().await;
        let ms = state.message_store.lock().await;
        let store = ms.as_ref().ok_or("message store not initialised")?;
        let key = sk.as_ref().ok_or("storage key not available")?;

        let stored = store
            .load_undelivered_messages(peer_key_hex)
            .map_err(|e| AppError::invalid(format!("load undelivered: {e}")))?;

        let mut decrypted = Vec::with_capacity(stored.len());
        for msg in &stored {
            let bytes = MessageStore::decrypt_stored_content(
                &msg.content_encrypted,
                &msg.content_nonce,
                msg.content_key_wrapped.as_deref(),
                key,
            )
            .map_err(|e| {
                tracing::error!(message_id = %msg.id, error = %e, "could not decrypt queued message");
                AppError::storage(format!("could not decrypt queued message {}", msg.id))
            })?;
            let text = String::from_utf8(bytes).map_err(|e| {
                tracing::error!(message_id = %msg.id, error = %e, "queued message is not valid UTF-8");
                AppError::storage(format!("queued message {} is not valid UTF-8", msg.id))
            })?;
            decrypted.push((msg.id.clone(), text, msg.expires_at, msg.timestamp));
        }
        decrypted
    };

    if decrypted.is_empty() {
        return Ok(0);
    }

    // Sending remains serialized by the peer connection lock. The queue is
    // read only after acquiring it, so two simultaneous connection callbacks
    // cannot both send the same pending batch.
    let mut sent_count = 0u32;
    let mut completed = Vec::new();
    for (msg_id, text, expires_at, timestamp) in &decrypted {
        let expiry_status = if let Some(expires_at) = expires_at {
            let remaining = *expires_at - chrono::Utc::now().timestamp();
            if remaining <= 0 {
                Some(MessageDeliveryStatus::Expired)
            } else {
                let PeerConnection {
                    session,
                    write_half,
                    ..
                } = &mut *conn;
                let timestamp = u64::try_from(*timestamp).map_err(|e| {
                    AppError::storage(format!(
                        "invalid timestamp for queued message {msg_id}: {e}"
                    ))
                })?;
                let result = session
                    .send_text_with_id_and_timer(
                        write_half,
                        msg_id,
                        text,
                        Some(remaining as u64),
                        timestamp,
                    )
                    .await;
                match result {
                    Ok(()) => None,
                    Err(e) => {
                        tracing::warn!(message_id = %msg_id, error = %e, "failed to flush queued message");
                        break;
                    }
                }
            }
        } else {
            let PeerConnection {
                session,
                write_half,
                ..
            } = &mut *conn;
            let timestamp = u64::try_from(*timestamp).map_err(|e| {
                AppError::storage(format!(
                    "invalid timestamp for queued message {msg_id}: {e}"
                ))
            })?;
            let result = session
                .send_text_with_id_and_timer(write_half, msg_id, text, None, timestamp)
                .await;
            match result {
                Ok(()) => None,
                Err(e) => {
                    tracing::warn!(message_id = %msg_id, error = %e, "failed to flush queued message");
                    break;
                }
            }
        };

        let status = expiry_status.unwrap_or(MessageDeliveryStatus::Sent);
        let ms = state.message_store.lock().await;
        if let Some(store) = ms.as_ref() {
            match store.mark_delivered(msg_id) {
                Ok(()) => {
                    completed.push((msg_id.clone(), status));
                    if status == MessageDeliveryStatus::Sent {
                        sent_count += 1;
                    }
                }
                Err(e) => tracing::error!(
                    message_id = %msg_id,
                    error = %e,
                    "message was sent but its queue status could not be saved"
                ),
            }
        }
    }

    drop(conn);
    for (message_id, status) in completed {
        if let Err(e) = app_handle.emit(
            "m2m://message-delivery",
            MessageDeliveryEvent {
                peer_key_hex: peer_key_hex.to_string(),
                message_id,
                status,
            },
        ) {
            tracing::error!(peer = %peer_key_hex, error = %e, "failed to notify UI of queued message status");
        }
    }

    Ok(sent_count)
}

#[derive(Debug, Clone, serde::Serialize)]
struct MessageDeliveryEvent {
    peer_key_hex: String,
    message_id: String,
    status: MessageDeliveryStatus,
}

pub(crate) fn schedule_offline_queue_flush(
    app_handle: tauri::AppHandle,
    state: Arc<AppState>,
    peer_key_hex: String,
) {
    tokio::spawn(async move {
        if let Err(e) = flush_offline_queue(&app_handle, &state, &peer_key_hex).await {
            tracing::error!(peer = %peer_key_hex, error = %e, "failed to flush offline message queue");
        }
    });
}

/// Mute a conversation — no native notifications for new messages.
#[tauri::command]
pub async fn mute_conversation(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
) -> Result<(), AppError> {
    let mut muted = state.muted_conversations.write().await;
    muted.insert(peer_key_hex);
    Ok(())
}

/// Unmute a conversation — restore native notifications.
#[tauri::command]
pub async fn unmute_conversation(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
) -> Result<(), AppError> {
    let mut muted = state.muted_conversations.write().await;
    muted.remove(&peer_key_hex);
    Ok(())
}

/// Get all muted conversations (list of peer_key_hex values).
#[tauri::command]
pub async fn get_muted_conversations(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<String>, AppError> {
    let muted = state.muted_conversations.read().await;
    Ok(muted.iter().cloned().collect())
}

/// Toggle favorite status for a conversation.
#[tauri::command]
pub async fn toggle_favorite(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
) -> Result<bool, AppError> {
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    let new_val = store
        .toggle_favorite(&peer_key_hex)
        .map_err(|e| AppError::storage(format!("db error: {e}")))?;
    Ok(new_val)
}

/// Toggle archive status for a conversation.
#[tauri::command]
pub async fn toggle_archive(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
) -> Result<bool, AppError> {
    let ms = state.message_store.lock().await;
    let store = ms.as_ref().ok_or("message store not initialised")?;
    let new_val = store
        .toggle_archive(&peer_key_hex)
        .map_err(|e| AppError::storage(format!("db error: {e}")))?;
    Ok(new_val)
}

/// Send typing indicator to a peer (fire-and-forget).
///
/// Cover traffic (roadmap §4): when enabled, indicator timing is randomized
/// (0–600 ms) so keystroke cadence — typing speed, pauses between words —
/// is not observable in frame arrival times.
#[tauri::command]
pub async fn send_typing_indicator(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    typing: bool,
) -> Result<(), AppError> {
    if state.security_config.read().await.cover_typing_traffic {
        let jitter = rand::random::<u64>() % 600;
        if jitter > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(jitter)).await;
        }
    }
    if let Some(conn_arc) = state.peer_connection(&peer_key_hex).await {
        let mut conn = conn_arc.lock().await;
        let packet_type = if typing {
            PacketType::TypingIndicator
        } else {
            PacketType::TypingIndicatorClear
        };
        let PeerConnection {
            session,
            write_half,
            ..
        } = &mut *conn;
        session
            .send_encrypted_typed(write_half, packet_type, b"")
            .await
            .map_err(|e| AppError::invalid(format!("failed to send typing indicator: {e}")))?;
    }
    Ok(())
}

/// Search messages in a conversation (case-insensitive, limited to 100 results).
#[tauri::command]
pub async fn search_messages(
    state: State<'_, Arc<AppState>>,
    peer_key_hex: String,
    query: String,
) -> Result<Vec<ChatMessage>, AppError> {
    let messages: Vec<ChatMessage> = {
        // Lock order: `storage_key` before `message_store`, the
        // order used by every other read path. See
        // `commands::util::LOCK_ORDER` for why.
        let sk = state.storage_key.read().await;
        let ms = state.message_store.lock().await;
        if let (Some(store), Some(key)) = (ms.as_ref(), sk.as_ref()) {
            let stored = store
                .load_messages(&peer_key_hex, 500)
                .map_err(|e| AppError::storage(format!("db error: {e}")))?;
            let query_lower = query.to_lowercase();
            stored
                .into_iter()
                .filter_map(|m| {
                    if m.deleted {
                        return None;
                    }
                    // Decrypt content to search
                    let decrypted = MessageStore::decrypt_stored_content(
                        &m.content_encrypted,
                        &m.content_nonce,
                        m.content_key_wrapped.as_deref(),
                        key,
                    )
                    .ok()?;
                    let text = String::from_utf8(decrypted).ok()?;
                    if text.to_lowercase().contains(&query_lower) {
                        // Only store the ID and timestamp — frontend already has content
                        let direction = if m.direction == "sent" {
                            "sent"
                        } else {
                            "received"
                        };
                        Some(ChatMessage::new(
                            m.id.clone(),
                            text,
                            direction.to_string(),
                            m.timestamp as u64,
                        ))
                    } else {
                        None
                    }
                })
                .take(100)
                .collect()
        } else {
            Vec::new()
        }
    };
    Ok(messages)
}
