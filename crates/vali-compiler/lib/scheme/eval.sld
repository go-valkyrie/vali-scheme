;;; (scheme eval): evaluating data as code (R7RS 6.12). An environment is a
;;; set of imports, checked when it is made; evaluated code sees only
;;; those, and its definitions stay its own.
;;;
;;; A Rust procedure cannot run Scheme code, so %eval-prepare compiles and
;;; loads the code, with any library it needs that is not loaded yet, and
;;; returns what to run: each new library's body, then the code's. eval
;;; runs them in order, the code in tail position.
;;;
;;; Each new library is registered before its body runs. One whose body
;;; does not return, and those after it, are unregistered, so nothing links
;;; to a library whose variables were never set and a later eval loads it
;;; afresh (ADR 0026 #29).

(define-library (scheme eval)
  (import (scheme base)
          (only (vali primitive)
                %environment %eval-abandon %eval-instantiated %eval-prepare))
  (export eval environment)
  (begin
    (define (environment . sets) (apply %environment sets))

    ;; Runs the bodies of `libraries`, each `(identity . body)`, in order.
    ;; The loop walks its own list, not `left`, so a continuation captured
    ;; in a body still finds the bodies after it when it is re-entered;
    ;; `left` is only what the after-thunk abandons.
    (define (instantiate libraries)
      (let ((left libraries))
        (dynamic-wind
          (lambda () #f)
          (lambda ()
            (let loop ((rest libraries))
              (if (pair? rest)
                  (begin
                    ((cdar rest))
                    (%eval-instantiated (caar rest))
                    (set! left (cdr rest))
                    (loop (cdr rest))))))
          (lambda () (for-each (lambda (library) (%eval-abandon (car library))) left)))))

    (define (eval expr-or-def environment)
      (let ((prepared (%eval-prepare expr-or-def environment)))
        (if (pair? (car prepared))
            (instantiate (car prepared)))
        ((cdr prepared))))))
