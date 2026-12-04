---- MODULE SendQueue ----
EXTENDS Naturals, FiniteSets

CONSTANTS Messages, MaxAttempts, MaxSerial

VARIABLES
    phase,
    attempts,
    serial,
    ambiguous,
    cidGen,
    inflight,
    hubSeenGen,
    hubDelivered,
    userRetried

vars == <<phase, attempts, serial, ambiguous, cidGen, inflight, hubSeenGen, hubDelivered, userRetried>>

Phases == {"absent", "ready", "uncertain", "held", "done", "discarded"}

Init ==
    /\ phase = [m \in Messages |-> "absent"]
    /\ attempts = [m \in Messages |-> 0]
    /\ serial = [m \in Messages |-> 0]
    /\ ambiguous = [m \in Messages |-> FALSE]
    /\ cidGen = [m \in Messages |-> 0]
    /\ inflight = "none"
    /\ hubSeenGen = [m \in Messages |-> {}]
    /\ hubDelivered = [m \in Messages |-> 0]
    /\ userRetried = [m \in Messages |-> FALSE]

\* Store::enqueue_outbox (crates/postbox-store/src/outbox.rs)
Enqueue(m) ==
    /\ phase[m] = "absent"
    /\ phase' = [phase EXCEPT ![m] = "ready"]
    /\ attempts' = [attempts EXCEPT ![m] = 0]
    /\ serial' = [serial EXCEPT ![m] = 0]
    /\ ambiguous' = [ambiguous EXCEPT ![m] = FALSE]
    /\ cidGen' = [cidGen EXCEPT ![m] = 1]
    /\ UNCHANGED <<inflight, hubSeenGen, hubDelivered, userRetried>>

\* Store::claim_next_ready_outbox (crates/postbox-store/src/outbox.rs)
ClaimNextReady(m) ==
    /\ \A k \in Messages : phase[k] /= "uncertain"
    /\ inflight = "none"
    /\ phase[m] = "ready"
    /\ serial[m] < MaxSerial
    /\ LET nextSerial == serial[m] + 1 IN
        /\ phase' = [phase EXCEPT ![m] = "uncertain"]
        /\ serial' = [serial EXCEPT ![m] = nextSerial]
        /\ inflight' = <<m, nextSerial, cidGen[m]>>
    /\ UNCHANGED <<attempts, ambiguous, cidGen, hubSeenGen, hubDelivered, userRetried>>

\* Hub confirms status == "sent" (deduped by client_id) + Store::acknowledge_outbox
HubAck(m) ==
    /\ inflight /= "none"
    /\ inflight[1] = m
    /\ phase[m] = "uncertain"
    /\ serial[m] = inflight[2]
    /\ LET g == inflight[3] IN
        /\ IF g \in hubSeenGen[m]
           THEN UNCHANGED <<hubSeenGen, hubDelivered>>
           ELSE /\ hubSeenGen' = [hubSeenGen EXCEPT ![m] = @ \cup {g}]
                /\ hubDelivered' = [hubDelivered EXCEPT ![m] = @ + 1]
    /\ phase' = [phase EXCEPT ![m] = "done"]
    /\ inflight' = "none"
    /\ UNCHANGED <<attempts, serial, ambiguous, cidGen, userRetried>>

\* Store::mark_outbox_retryable + apply_outcome (crates/postbox-core/src/outbox.rs)
\* Models both clean pre-delivery failures (hubAccepted = FALSE) and ambiguous
\* timeout/5xx failures where the Hub actually accepted the message (hubAccepted = TRUE).
RetryableFail(m, hubAccepted) ==
    /\ inflight /= "none"
    /\ inflight[1] = m
    /\ phase[m] = "uncertain"
    /\ serial[m] = inflight[2]
    /\ attempts[m] < MaxAttempts
    /\ LET g == inflight[3]
           nextAttempts == attempts[m] + 1
       IN
        /\ IF hubAccepted /\ g \notin hubSeenGen[m]
           THEN /\ hubSeenGen' = [hubSeenGen EXCEPT ![m] = @ \cup {g}]
                /\ hubDelivered' = [hubDelivered EXCEPT ![m] = @ + 1]
           ELSE UNCHANGED <<hubSeenGen, hubDelivered>>
        /\ attempts' = [attempts EXCEPT ![m] = nextAttempts]
        /\ ambiguous' = [ambiguous EXCEPT ![m] = @ \/ hubAccepted]
        /\ phase' = [phase EXCEPT ![m] = IF nextAttempts < MaxAttempts THEN "ready" ELSE "held"]
    /\ inflight' = "none"
    /\ UNCHANGED <<serial, cidGen, userRetried>>

\* Store::mark_outbox_held (401/403/409/Signal-TG 429 or attachment unavailable)
TerminalHold(m) ==
    /\ inflight /= "none"
    /\ inflight[1] = m
    /\ phase[m] = "uncertain"
    /\ serial[m] = inflight[2]
    /\ attempts[m] < MaxAttempts
    /\ attempts' = [attempts EXCEPT ![m] = @ + 1]
    /\ phase' = [phase EXCEPT ![m] = "held"]
    /\ inflight' = "none"
    /\ UNCHANGED <<serial, ambiguous, cidGen, hubSeenGen, hubDelivered, userRetried>>

\* Process crash mid-send + Store::recover_uncertain_on_startup
CrashAndRecover(m, hubAccepted) ==
    /\ inflight /= "none"
    /\ inflight[1] = m
    /\ phase[m] = "uncertain"
    /\ LET g == inflight[3] IN
        IF hubAccepted /\ g \notin hubSeenGen[m]
        THEN /\ hubSeenGen' = [hubSeenGen EXCEPT ![m] = @ \cup {g}]
             /\ hubDelivered' = [hubDelivered EXCEPT ![m] = @ + 1]
        ELSE UNCHANGED <<hubSeenGen, hubDelivered>>
    /\ phase' = [phase EXCEPT ![m] = "held"]
    /\ ambiguous' = [ambiguous EXCEPT ![m] = TRUE]
    /\ inflight' = "none"
    /\ UNCHANGED <<attempts, serial, cidGen, userRetried>>

\* Store::user_retry_outbox_with_new_client_id (explicit user retry on a held row)
UserRetry(m) ==
    /\ phase[m] = "held"
    /\ ~userRetried[m]
    /\ serial[m] < MaxSerial
    /\ cidGen' = [cidGen EXCEPT ![m] = 2]
    /\ phase' = [phase EXCEPT ![m] = "ready"]
    /\ attempts' = [attempts EXCEPT ![m] = 0]
    /\ ambiguous' = [ambiguous EXCEPT ![m] = FALSE]
    /\ userRetried' = [userRetried EXCEPT ![m] = TRUE]
    /\ UNCHANGED <<serial, inflight, hubSeenGen, hubDelivered>>

\* Store::discard_outbox (refuses phase = "uncertain")
Discard(m) ==
    /\ phase[m] \in {"ready", "held"}
    /\ phase' = [phase EXCEPT ![m] = "discarded"]
    /\ UNCHANGED <<attempts, serial, ambiguous, cidGen, inflight, hubSeenGen, hubDelivered, userRetried>>

\* Stuttering end-state action so TLC deadlock checking passes once every message settles.
Done ==
    /\ inflight = "none"
    /\ \A m \in Messages : phase[m] \in {"done", "held", "discarded"}
    /\ UNCHANGED vars

Next ==
    \/ \E m \in Messages : Enqueue(m)
    \/ \E m \in Messages : ClaimNextReady(m)
    \/ \E m \in Messages : HubAck(m)
    \/ \E m \in Messages, a \in BOOLEAN : RetryableFail(m, a)
    \/ \E m \in Messages : TerminalHold(m)
    \/ \E m \in Messages, a \in BOOLEAN : CrashAndRecover(m, a)
    \/ \E m \in Messages : UserRetry(m)
    \/ \E m \in Messages : Discard(m)
    \/ Done

TypeOK ==
    /\ \A m \in Messages : phase[m] \in Phases
    /\ \A m \in Messages : attempts[m] \in 0..MaxAttempts
    /\ \A m \in Messages : serial[m] \in 0..MaxSerial
    /\ \A m \in Messages : ambiguous[m] \in BOOLEAN
    /\ \A m \in Messages : cidGen[m] \in 0..2
    /\ \A m \in Messages : hubDelivered[m] \in 0..2
    /\ \A m \in Messages : userRetried[m] \in BOOLEAN

SingleInflight ==
    Cardinality({m \in Messages : phase[m] = "uncertain"}) <= 1

InflightIsUncertain ==
    inflight /= "none" =>
        /\ phase[inflight[1]] = "uncertain"
        /\ serial[inflight[1]] = inflight[2]

UncertainHasSerial ==
    \A m \in Messages : phase[m] = "uncertain" => serial[m] >= 1

NoSilentAutoDouble ==
    \A m \in Messages : ~userRetried[m] => hubDelivered[m] <= 1

NoSilentLoss ==
    \A m \in Messages : phase[m] = "done" => hubDelivered[m] >= 1

AutoSendsBounded ==
    \A m \in Messages : attempts[m] <= MaxAttempts

====
