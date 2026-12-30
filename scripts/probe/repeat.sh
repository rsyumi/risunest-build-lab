# The scenes in which the two builds differed, eight times each.
export REVIEW_TIMES=8 REVIEW_UP=2000 REVIEW_PLACES='below, in view/below, not in view/three rows' REVIEW_HEIGHTS=700/60 REVIEW_MODES='gui edit'
bash scripts/probe/place2.sh reviewPlace --project webkit
