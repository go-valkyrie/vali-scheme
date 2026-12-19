;;; requirement: a list map or filter returned never changes when a continuation captured while it was built is entered again
;;; found-in: the counting strategies reverse the lists library loops build in place
;;; kind: scheme

(import (scheme base) (srfi 1) (srfi 64))

;; Calls `(build note)`, where `(note x)` gives `x` and captures a
;; continuation when `x` is `at`, then enters it again with each of
;; `values` in turn. What every pass returned, in order.
(define (passes at values build)
  (let ((k #f) (left values) (results '()))
    (let ((r (build (lambda (x)
                      (call/cc (lambda (c)
                        (when (and (not k) (eqv? x at)) (set! k c))
                        x))))))
      (set! results (cons r results))
      (if (null? left)
          (reverse results)
          (let ((v (car left)))
            (set! left (cdr left))
            (k v))))))

(test-begin "library-lists-survive-reentry")

;; Captured at the first, a middle and the last element.
(test-equal '((1 2 3 4) (a 2 3 4) (b 2 3 4))
  (passes 1 '(a b) (lambda (note) (map note '(1 2 3 4)))))
(test-equal '((1 2 3 4) (1 2 a 4) (1 2 b 4))
  (passes 3 '(a b) (lambda (note) (map note '(1 2 3 4)))))
(test-equal '((1 2 3 4) (1 2 3 a) (1 2 3 b))
  (passes 4 '(a b) (lambda (note) (map note '(1 2 3 4)))))
(test-equal '((1) (a)) (passes 1 '(a) (lambda (note) (map note '(1)))))

;; Several lists.
(test-equal '((11 22 33) (11 a 33) (11 b 33))
  (passes 22 '(a b)
    (lambda (note) (map (lambda (x y) (note (+ x y))) '(1 2 3) '(10 20 30)))))

;; The SRFI 1 loops.
(test-equal '((2 4 6) (2 6) (2 4 6))
  (passes 4 '(#f 4)
    (lambda (note) (filter (lambda (x) (and (even? x) (note x))) '(1 2 3 4 5 6)))))
(test-equal '((2 4 6) (2 6) (2 9 6))
  (passes 4 '(#f 9)
    (lambda (note) (filter-map (lambda (x) (and (even? x) (note x))) '(1 2 3 4 5 6)))))
(test-equal '(((1 2 3) (4 5)) ((1 3) (2 4 5)) ((1 2 3) (4 5)))
  (passes 2 '(#f #t)
    (lambda (note)
      (call-with-values
        (lambda () (partition (lambda (x) (and (< x 4) (note x))) '(1 2 3 4 5)))
        list))))
(test-equal '((1 2 3) (1) (1 2 3))
  (passes 2 '(#f #t) (lambda (note) (take-while note '(1 2 3)))))
(test-equal '((1 2 3) (1 2) (1 2 3))
  (passes 3 '(#f #t) (lambda (note) (take-while note '(1 2 3)))))

;; A continuation captured at every element, all of them kept, and each
;; entered once the list is done.
(let* ((ks '()) (results '())
       (r (map (lambda (x) (call/cc (lambda (c) (set! ks (cons c ks)) x)))
               '(1 2 3 4 5))))
  (set! results (cons r results))
  (when (and (pair? ks) (< (length results) 6))
    ;; Entering one captures the later elements' again: drop this one.
    (let ((k (list-ref ks (- (length ks) 1))))
      (set! ks (if (< (length results) 5) ks '()))
      (k 'z)))
  (test-equal '(1 2 3 4 5) (last results))
  (test-assert (every (lambda (l) (equal? l '(z 2 3 4 5)))
                      (drop-right results 1))))

;; The continuation is dropped, and garbage collected, before the end.
(let ((k #f))
  (define r
    (map (lambda (x)
           (cond ((= x 2) (call/cc (lambda (c) (set! k c) x)))
                 ((= x 3) (set! k #f) (length (make-list 100000 0)) x)
                 (else x)))
         '(1 2 3 4)))
  (test-equal '(1 2 3 4) r))

;; The function leaves by a guard, and maps inside itself.
(test-equal '(1 caught 3)
  (map (lambda (x) (guard (e (#t 'caught)) (if (= x 2) (raise 'oops) x))) '(1 2 3)))
(test-equal '((1 2) (3) ())
  (map (lambda (l) (map (lambda (x) x) l)) '((1 2) (3) ())))

;; The arguments are left alone, and the results can be changed.
(let* ((l (list 1 2 3)) (r (map (lambda (x) x) l)) (f (filter odd? l)))
  (set-car! r 'x)
  (set-cdr! f '(y))
  (test-equal '(1 2 3) l)
  (test-equal '(x 2 3) r)
  (test-equal '(1 y) f))

(test-end)
