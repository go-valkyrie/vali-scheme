;;; (vali exit): ending a run (R7RS 6.14). Ending a run reaches nothing
;;; outside the program, so it needs no capability: the host gets an exit
;;; error with the code, and decides what to do with it. A host that
;;; serves its own (scheme process-context) re-exports these.

(define-library (vali exit)
  (import (scheme base)
          (only (vali primitive) %exit %winders %set-winders! %set-handlers!
                %set-parameterization! %base-winders %set-exit-handler!))
  (export exit emergency-exit)
  (begin
    ;; Runs every outstanding after thunk, innermost first, each in its
    ;; dynamic-wind's dynamic environment. A winder is
    ;; #(before after handlers parameterization), as (scheme base) makes it.
    ;; A callback's run leaves the winders it started with to the run whose
    ;; bridge made it, which the exit reaches through the bridge, if the
    ;; bridge passes it on. That run then calls exit in place of the bridge
    ;; call, and so leaves its own (ADR 0004 #10).
    (define (unwind-all!)
      (let ((ws (%winders)))
        (if (and (pair? ws) (not (eq? ws (%base-winders))))
            (let ((w (car ws)))
              (%set-winders! (cdr ws))
              (%set-handlers! (vector-ref w 2))
              (%set-parameterization! (vector-ref w 3))
              ((vector-ref w 1))
              (unwind-all!)))))

    (define (exit . obj)
      (unwind-all!)
      (%exit (if (pair? obj) (car obj) #t) #f))

    (%set-exit-handler! exit)

    ;; Runs no after thunks, here or in a run a bridge passes it on to.
    (define (emergency-exit . obj)
      (%exit (if (pair? obj) (car obj) #t) #t))))
