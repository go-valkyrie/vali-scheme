;;; (vali async): futures, run when awaited (ADR 0026 #24 to #26).
;;;
;;; (spawn thunk) makes a future and starts it at once (ADR 0027): the
;;; call runs it while its own task waits, and cancels it, if it has not
;;; settled, when its own task ends; an exit in it ends the call.
;;;
;;; (future thunk) starts nothing: like a Rust future, it runs only while
;;; something awaits it, in a task of its own, with its own stack, driven
;;; inside the awaiting task's poll. It starts with the parameterization
;;; of the task that made it. What its thunk returns, or the condition it
;;; raises and does not handle, is kept, and every await gives it again,
;;; returning it or raising it, as force does; so the thunk runs under no
;;; handler of the task that made it, which is another task's.
;;;
;;; A future belongs to the call whose task made it, and only that call's
;;; tasks may await it. Of two tasks awaiting one future, the first runs it
;;; and the other waits; dropping the call, or the await, that runs it
;;; cancels it. The rest is (vali async primitives), in Rust.

(define-library (vali async)
  (import (scheme base)
          (only (vali primitive) %parameterization %set-parameterization!
                %become-future-task!)
          (vali async primitives))
  (export future spawn future? await await-all await-any future-cancel
          future-done? yield)
  (begin
    (define-record-type <future>
      (make-future cell thunk parameterization outcome)
      future?
      (cell future-cell)
      (thunk future-thunk set-future-thunk!)
      (parameterization future-parameterization)
      ;; #f until it settles; then (values v ...) or (raise . condition).
      (outcome future-outcome set-future-outcome!))

    ;; The future whose task is running, #f in a call's own task.
    (define current-future (make-parameter #f))

    (define (future thunk)
      (if (not (procedure? thunk))
          (error "future: expected a procedure" thunk))
      (make-future (%make-future-cell) thunk (%parameterization) #f))

    ;; (spawn thunk) starts the future at once, in a task the call runs
    ;; while its own task waits, whether or not anything awaits it; the
    ;; call cancels it when its own task ends (ADR 0027 #1 to #3).
    (define (spawn thunk)
      (let ((f (future thunk)))
        (refuse "spawn" (%spawn (future-cell f) (runner f)))
        f))

    ;; What the future's task runs: its thunk, under the parameterization
    ;; it was made with, keeping what it returns or raises.
    (define (runner f)
      (lambda ()
        (%become-future-task!)
        (%set-parameterization! (future-parameterization f))
        (parameterize ((current-future f))
          (let ((thunk (future-thunk f)))
            (set-future-thunk! f #f)
            (set-future-outcome!
             f
             (guard (e (#t (cons 'raise e)))
               (call-with-values thunk
                 (lambda results (cons 'values results)))))))))

    (define (check who f)
      (if (not (future? f))
          (error (string-append who ": expected a future") f)))

    (define (current-cell)
      (let ((f (current-future)))
        (and f (future-cell f))))

    ;; Why %drive or %future-cell-cancel! refused, as a condition from who.
    (define (refuse who code)
      (case code
        ((-2) (error (string-append who ": the future was cancelled")))
        ((-3) (error (string-append who
                                    ": awaiting this future would wait on itself")))
        ((-4) (error (string-append who
                                    ": this future belongs to another call")))
        ((-5) (error (string-append who
                                    ": a synchronous call runs no futures: make the call through a Call")))
        (else code)))

    ;; Runs or waits on fs, all of them, or with any? the first to settle,
    ;; whose index it gives.
    (define (drive who any? fs)
      (refuse who (%drive any? (current-cell) (map future-cell fs)
                          (map runner fs))))

    (define (outcome f)
      (let ((o (future-outcome f)))
        (if (eq? (car o) 'raise)
            (raise (cdr o))
            (apply values (cdr o)))))

    (define (await f)
      (check "await" f)
      (drive "await" #f (list f))
      (outcome f))

    ;; The futures' values, in a list, once all have settled; the first,
    ;; in order, that raised raises again, after one cancelled meanwhile.
    (define (await-all . fs)
      (for-each (lambda (f) (check "await-all" f)) fs)
      (drive "await-all" #f fs)
      (let loop ((fs fs) (out (quote ())))
        (if (null? fs)
            (reverse out)
            (loop (cdr fs) (cons (outcome (car fs)) out)))))

    ;; The value of the first of fs to settle. Those this await started
    ;; and that have not settled are cancelled.
    (define (await-any f . fs)
      (for-each (lambda (f) (check "await-any" f)) (cons f fs))
      (let ((fs (cons f fs)))
        (outcome (list-ref fs (drive "await-any" #t fs)))))

    (define (future-cancel f)
      (check "future-cancel" f)
      (= 1 (refuse "future-cancel" (%future-cell-cancel! (future-cell f)))))

    (define (future-done? f)
      (check "future-done?" f)
      (%future-cell-done? (future-cell f)))

    (define (yield) (%yield))))
