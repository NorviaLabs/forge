---- MODULE AutoModel ----
EXTENDS Naturals, TLC

CONSTANTS MaxTop, MaxTasks
VARIABLES position, successes, task, active, event, recovered
vars == <<position, successes, task, active, event, recovered>>

NoTurn == [top |-> MaxTop + 1, step |-> 0]
Min(a, b) == IF a < b THEN a ELSE b
Outcomes == {"work_failed", "succeeded", "provider_error", "denied", "cancelled", "manual_tier"}
Neutral == Outcomes \ {"work_failed", "succeeded"}

\* A restored position can be larger than the current ladder. Counts at or
\* above two have the same effect on future moves (including Rust saturation).
Init == /\ position \in 0..(MaxTop + 1)
        /\ successes \in 0..2
        /\ task = 0
        /\ active = NoTurn
        /\ event = "init"
        /\ recovered = FALSE

\* transition_to_new_task -> choose_auto_model -> on_turn_start. Each start
\* can see a different nonempty ladder. The current turn keeps its own top.
Start(top) == /\ active = NoTurn
              /\ task < MaxTasks
              /\ task' = task + 1
              /\ active' = [top |-> top, step |-> Min(position, top)]
              /\ event' = "start"
              /\ recovered' = FALSE
              /\ UNCHANGED <<position, successes>>

\* A model-step error may consume the task's one recovery. `eligible`
\* abstracts transport/status, cancellation, manual tier and fallback checks.
Recover(eligible, streamed) ==
    /\ active # NoTurn
    /\ ~recovered /\ eligible /\ ~streamed
    /\ recovered' = TRUE
    /\ event' = "recovery"
    /\ UNCHANGED <<position, successes, task, active>>

\* TurnEnd::of classifies outcomes; after_turn clamps position even when
\* neutral. The clamp is not an escalation on the ladder used by the turn.
Finish(outcome) ==
    /\ active # NoTurn
    /\ LET step == Min(position, active.top)
           down == outcome = "succeeded" /\ step > 0 /\ successes >= 1
       IN /\ position' = CASE recovered -> position
                               [] outcome = "work_failed" -> Min(step + 1, active.top)
                               [] down -> step - 1
                               [] OTHER -> step
          /\ successes' = IF recovered THEN successes
                           ELSE IF outcome = "work_failed" \/ down THEN 0
                           ELSE IF outcome = "succeeded" THEN Min(successes + 1, 2)
                           ELSE successes
    /\ active' = NoTurn
    /\ event' = outcome
    /\ UNCHANGED <<task, recovered>>

\* Reopen restores the last persisted Auto counters; the in-flight choice
\* isn't restored. A fresh prompt may start a new task, not replay this one.
Restart == /\ active # NoTurn
           /\ active' = NoTurn
           /\ event' = "restart"
           /\ UNCHANGED <<position, successes, task, recovered>>

Next == (\E top \in 0..MaxTop : Start(top))
        \/ (\E outcome \in Outcomes : Finish(outcome))
        \/ (\E eligible, streamed \in BOOLEAN : Recover(eligible, streamed))
        \/ Restart
        \/ (task = MaxTasks /\ active = NoTurn /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars

TypeOK == /\ position \in 0..(MaxTop + 1)
          /\ successes \in 0..2
          /\ task \in 0..MaxTasks
          /\ active \in {NoTurn} \cup [top : 0..MaxTop, step : 0..MaxTop]
          /\ event \in Outcomes \cup {"init", "start", "restart", "recovery"}
          /\ recovered \in BOOLEAN

ValidRung == IF active = NoTurn THEN TRUE
             ELSE active.step <= active.top /\ active.step = Min(position, active.top)

CompletedEvent == active # NoTurn /\ active' = NoTurn
NeutralDoesNotEscalate == [][(CompletedEvent /\ ~recovered /\ event' \in Neutral) =>
    (position' = active.step /\ successes' = successes)]_vars

WorkFailureStepsUp == [][(CompletedEvent /\ ~recovered /\ event' = "work_failed") =>
    (position' = Min(active.step + 1, active.top) /\ successes' = 0)]_vars

SuccessStepsDown == [][(CompletedEvent /\ ~recovered /\ event' = "succeeded") =>
    (IF active.step > 0 /\ successes >= 1
     THEN position' = active.step - 1 /\ successes' = 0
     ELSE position' = active.step /\ successes' = Min(successes + 1, 2))]_vars

FreshTasksOnly == [][IF active = NoTurn /\ active' # NoTurn
                    THEN task' = task + 1 ELSE task' = task]_vars

RestartPreservesProgress == [][(CompletedEvent /\ event' = "restart") =>
    (position' = position /\ successes' = successes /\ task' = task)]_vars

RecoveryPreservesWork == [][(~recovered /\ recovered') =>
    (active # NoTurn /\ UNCHANGED <<position, successes, task, active>>)]_vars

RecoveredTurnIsNeutral == [][(CompletedEvent /\ recovered) =>
    UNCHANGED <<position, successes>>]_vars
====
